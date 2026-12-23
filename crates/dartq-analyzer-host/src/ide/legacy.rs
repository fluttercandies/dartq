//! The classic-protocol side of the proxy (JetBrains, `dart
//! language-server --protocol=analyzer`): one JSON message per line, the
//! IDE's roots and overlays, the server's `analysis.errors` and status,
//! and the pin.
//!
//! The server's rows are the rows `dart analyze` reports — dartdev drives
//! the very same protocol ([`crate::server`]) — so they are kept as they
//! came, with file URIs (the client's `supportsUris`) spelled back as
//! paths. The 3.14+ `lsp.notification` diagnostics are stored and rebuilt
//! the LSP way, behind the SDK gate.
//!
//! # The pin's barrier
//!
//! A pin is `analysis.updateContent` adding the file's bytes, then one
//! removing the overlay (the server re-reads the disk), written back to
//! back under the writer lock; the remove's response is the baseline, and
//! the first `server.status` with `isAnalyzing: false` past it ends the
//! settle. The argument is [`crate::server`]'s `Server::update`, and on
//! 3.12 and 3.13 it holds for every batch the IDE's requests share with
//! the pin:
//!
//! * `AnalysisUpdateContentHandler.handle` calls `changeFile` on every
//!   driver and writes its response with no `await` in between.
//! * The `MessageScheduler` runs every queued request in one loop in a
//!   timer task (`processMessages`, started by `Future.delayed`), not
//!   awaiting a handler before starting the next
//!   (`allowOverlappingHandlers` is true and only an LSP client can
//!   change it), so the IDE's requests and the pin's run in one
//!   synchronous stretch with no microtask between them.
//! * The scheduler (`AnalysisDriverScheduler._run`) applies pending
//!   changes and decides working or idle in one synchronous step after
//!   `_hasWork.signal`; it resumes only off a microtask, and each status
//!   reaches the wire through microtasks (an async `StreamController`,
//!   then `sendStatusNotificationNew` → `_performOnIdleActions`, which
//!   writes synchronously and only on a change). A status decided before
//!   the task was written before it; one decided after it was decided
//!   with the remove applied. So every idle line past the response is an
//!   idle of a scheduler that had the change — and one comes: the pin
//!   always holds a file the server reported on (it analyzes it), so
//!   `changeFile` gives the scheduler work, it turns busy if it was not,
//!   and turns idle only when no driver has a file left to analyze, with
//!   every result (written before the status) out.
//!
//! Unlike the LSP's progress cycle there is nothing asynchronous between
//! the scheduler's decision and the line, so no busy folds into an
//! earlier period and one round proves the pin.
//!
//! # Plugins: refused, and why
//!
//! The status line is not the scheduler's alone: `_performOnIdleActions`
//! sends `serverStatusAnalyzing || isPluginAnalyzing ||
//! !pluginManager.initializedCompleter.isCompleted`. The argument above
//! needs every idle line to be the scheduler's own decision, which holds
//! only while no plugin status arrives: the plugin's flips are messages
//! of the plugin isolate, tasks of their own, and one landing while the
//! scheduler waits out a `_pumpEventQueue` timer (status still idle, the
//! pin's change not yet applied) writes an idle line the pin's analysis
//! never reached. Nor does the line prove the plugins done: the plugin
//! server (`PluginServer._handleContentChanged`,
//! `_analyzeAllFilesInContextCollection`, `analysis_server_plugin`) sends
//! `isAnalyzing: true` on entering each request and `false` on leaving
//! it, with no count, and runs requests concurrently — the IDE's
//! debounced overlays, the server's watch events and a pin's add and
//! remove overlap, and the first to finish turns the status idle while
//! another still analyzes ([`crate::server`]'s module docs measured it:
//! idle at 118 s with 7 of 116 plugin rows in; 0.3.26, the 3.13 plugin
//! server, reports the scheduler's `isWorking` instead, which turns idle
//! before the asynchronous `_handleResolvedUnit` pushes). So on 3.12 and
//! 3.13 a workspace
//! whose options configure plugins refuses under this protocol — neither
//! the core rows nor the plugin rows the server merges into
//! `analysis.errors` have a completion signal to stand behind.
//!
//! A workspace whose plugins the sidecar admits is answered: the plugins
//! move out of the server (`offload`), so its status is the scheduler's
//! alone again and the argument above holds for the core rows; the
//! plugin rows come from the sidecar, merged into `analysis.errors` the
//! server's way.

use std::borrow::Cow;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use parking_lot::Mutex;
use rustc_hash::FxHashMap as HashMap;
use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{Value, json};

use super::lsp::Frame;
use super::offload::Offload;
use super::proxy::{
    self, CYCLE_GRACE, Doc, Effect, ID_PREFIX, Pin, SETTLE, Session, State, Wire, file_uri, id_key,
};
use super::rows::path_of_uri;
use super::text;
use crate::report::Row;
use crate::support::Version;
use crate::{Aim, covered};

/// Arguments that change nothing the server analyzes.
const ALLOWED_PREFIXES: [&str; 2] = ["--client-id=", "--client-version="];
const ALLOWED: [&str; 2] = ["--protocol=analyzer", "--suppress-analytics"];
const SUBCOMMAND: &str = "language-server";

/// The IDE requests the proxy observes.
const IDE_METHODS: [&str; 9] = [
    "server.setSubscriptions",
    "server.setClientCapabilities",
    "server.shutdown",
    "analysis.setAnalysisRoots",
    "analysis.updateContent",
    "analysis.reanalyze",
    "analysis.setPriorityFiles",
    "edit.getFixes",
    "edit.getAssists",
];
/// The server notifications the proxy observes.
const SERVER_EVENTS: [&str; 6] = [
    "server.status",
    "server.error",
    "server.pluginError",
    "analysis.errors",
    "analysis.flushResults",
    "lsp.notification",
];

/// Whether the IDE's arguments start the classic protocol: JetBrains
/// runs `dart <vm options> language-server … --protocol=analyzer`.
pub(super) fn speaks(args: &[String]) -> bool {
    args.first().is_some_and(|first| first == SUBCOMMAND)
        && args.iter().any(|arg| arg == "--protocol=analyzer")
}

/// The status counters at one point of the server's stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Mark {
    busy: u64,
    idle: u64,
    analyzing: bool,
}

/// What the classic traffic has told.
#[derive(Default)]
pub(super) struct Legacy {
    /// `server.status` subscribed.
    status: bool,
    /// The client spells files as URIs (`supportsUris`).
    uris: bool,
    /// The first roots the IDE set, sorted: included, excluded.
    roots: Option<(Vec<PathBuf>, Vec<PathBuf>)>,
    /// The first roots request until the server answers it.
    roots_pending: Option<String>,
    roots_answered: bool,
    /// The idle count when the first roots went to the server.
    roots_idle: u64,
    analyzing: bool,
    busy: u64,
    idle: u64,
    /// Every file's latest `analysis.errors` list as the server spelled
    /// it, empty lists included: the wire bytes are the smallest form of
    /// the rows, which only a query's covered files ever need parsed.
    errors: HashMap<PathBuf, Box<RawValue>>,
    /// 3.14+: `textDocument/publishDiagnostics` over `lsp.notification`.
    lsp_diagnostics: HashMap<String, Vec<Value>>,
    /// Responses to the proxy's own requests.
    responses: HashMap<String, Result<Mark, String>>,
    /// Edit requests the sidecar answers too, by request id.
    asks: HashMap<String, &'static str>,
}

impl Legacy {
    fn mark(&self) -> Mark {
        Mark {
            busy: self.busy,
            idle: self.idle,
            analyzing: self.analyzing,
        }
    }

    /// The first analysis past the first roots has ended.
    fn settled_first(&self) -> bool {
        self.roots_answered && !self.analyzing && self.idle > self.roots_idle
    }

    /// A file as the client spells it.
    fn spell(&self, path: &Path) -> String {
        if self.uris {
            file_uri(path)
        } else {
            path.display().to_string()
        }
    }

    /// A file the IDE names, as the server reads it (`fromClientFilePath`
    /// under the client's capabilities): a `file:` URI or a path, absolute
    /// and normalized (`isAbsoluteAndNormalized`) — else nothing.
    fn path(&self, spelled: &str) -> Option<PathBuf> {
        let path = if self.uris {
            path_of_uri(spelled)?
        } else {
            PathBuf::from(spelled)
        };
        normalized(&path).then_some(path)
    }
}

/// Whether `path` is absolute and spelled as its normal form: no `.` or
/// `..`, no doubled or trailing separator.
fn normalized(path: &Path) -> bool {
    use std::path::Component;
    path.is_absolute()
        && path
            .components()
            .all(|part| matches!(part, Component::RootDir | Component::Normal(_)))
        && path.components().collect::<PathBuf>().as_os_str() == path.as_os_str()
}

/// A file the server names: a URI under `supportsUris`, else a path (an
/// absolute path never starts with `file:`).
fn server_path(spelled: &str) -> Option<PathBuf> {
    if spelled.starts_with("file:") {
        path_of_uri(spelled)
    } else {
        Some(PathBuf::from(spelled))
    }
}

/// The server's `analysis.errors`, its list kept as a slice of the line.
#[derive(Deserialize)]
struct ErrorsParams<'a> {
    #[serde(borrow)]
    file: Cow<'a, str>,
    #[serde(borrow)]
    errors: &'a RawValue,
}

#[derive(Deserialize)]
struct Errors<'a> {
    #[serde(borrow)]
    event: Cow<'a, str>,
    #[serde(borrow)]
    params: ErrorsParams<'a>,
}

/// `dart`'s arguments are the IDE's: they already name the subcommand.
fn server_args(args: &[String]) -> (Vec<String>, Vec<String>) {
    let odd = args
        .iter()
        .skip(1)
        .filter(|arg| {
            !ALLOWED.contains(&arg.as_str())
                && !ALLOWED_PREFIXES
                    .iter()
                    .any(|prefix| arg.starts_with(prefix))
        })
        .cloned()
        .collect();
    (args.to_vec(), odd)
}

/// One request of the proxy's own whose response is swallowed.
fn own_request(method: &str, params: Value) -> Vec<u8> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let id = format!(
        "{ID_PREFIX}o{}",
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    json!({"id": id, "method": method, "params": params})
        .to_string()
        .into_bytes()
}

/// One line: `Message` without its `\n`; a tail the stream ended in
/// without one is `Garbage`, passed on as it is.
fn read(reader: &mut impl BufRead) -> io::Result<Frame> {
    let mut line = Vec::new();
    if reader.read_until(b'\n', &mut line)? == 0 {
        return Ok(Frame::Eof);
    }
    if line.last() == Some(&b'\n') {
        line.pop();
        Ok(Frame::Message(line))
    } else {
        Ok(Frame::Garbage(line))
    }
}

fn write(writer: &mut impl Write, body: &[u8]) -> io::Result<()> {
    writer.write_all(body)?;
    writer.write_all(b"\n")
}

impl Wire for Legacy {
    const NAME: &'static str = "legacy";
    /// Read against 3.12.2 and 3.13.7 (`pkg/analysis_server`), which
    /// agree on every fact of the module docs: `AnalysisUpdateContentHandler`
    /// and `LegacyAnalysisServer.updateContent` (3.13 drops only the extra
    /// `notifyDeclarationsTracker` → `scheduler.notify()`; `changeFile`
    /// notifies itself), `MessageScheduler.processMessages` (3.13 changes
    /// only LSP cancellation), `debounceRequests`, `_performOnIdleActions`
    /// and `sendStatusNotificationNew`, the notification manager's
    /// `recordAnalysisErrors` / `_isIncluded` and its `analysis.errors`
    /// (3.13 has no `lsp.notification` diagnostics), and the
    /// `edit.getFixes` / `edit.getAssists` merges.
    /// 3.11.6: the same facts (`tools/ide-upstream` holds every core
    /// fact on it); no plugin offload there (no verified sidecar pair).
    const VERIFIED: &'static [(u32, u32)] = &[(3, 11), (3, 12), (3, 13)];

    fn command(args: &[String]) -> (Vec<String>, Vec<String>) {
        server_args(args)
    }

    fn read(reader: &mut impl BufRead) -> io::Result<Frame> {
        read(reader)
    }

    fn write(writer: &mut impl Write, body: &[u8]) -> io::Result<()> {
        write(writer, body)
    }

    fn ide_message(state: &Mutex<State<Self>>, body: &[u8]) -> Effect {
        if !proxy::wanted(body, &IDE_METHODS) {
            return Effect::Forward;
        }
        let message: Option<Value> = serde_json::from_slice(body).ok();
        let mut state = state.lock();
        match message {
            Some(message) => observe_ide(&mut state, &message),
            None => {
                state.refuse("the IDE sent a message that is not JSON");
                Effect::Forward
            }
        }
    }

    fn server_message(state: &Mutex<State<Self>>, body: &[u8]) -> bool {
        // The roots' response has no name to find: until it comes,
        // everything is read.
        let pending = state.lock().wire.roots_pending.is_some();
        if !pending && !proxy::wanted(body, &SERVER_EVENTS) {
            return true;
        }
        // The one big notification: its list kept as it came, never
        // through a `Value` tree.
        if proxy::wanted(body, &["analysis.errors"])
            && let Ok(Errors { event, params }) = serde_json::from_slice::<Errors<'_>>(body)
            && event == "analysis.errors"
        {
            let mut state = state.lock();
            let path = server_path(&params.file);
            errors_of(&mut state, params);
            // A file with plugin rows gets the merged list in place of the
            // server's.
            if let Some(path) = path
                && state.plugins.contains_key(&path)
            {
                if let Some(frame) = publish(&mut state, &path) {
                    state.outbox.push(frame);
                }
                return false;
            }
            return true;
        }
        let message: Value = match serde_json::from_slice(body) {
            Ok(message) => message,
            Err(_) => {
                // The server's debug lines are not JSON; the IDE skips
                // them, and a watched one would be no notification.
                return true;
            }
        };
        if message["event"] == "analysis.errors" {
            state.lock().refuse("unreadable analysis.errors");
            return true;
        }
        observe_server(&mut state.lock(), &message)
    }

    fn refusals(&self, reasons: &mut Vec<String>) {
        if !self.status {
            reasons.push("the IDE takes no server status".into());
        }
        if self.roots.is_none() {
            reasons.push("the IDE has set no analysis roots".into());
        }
    }

    fn reported(&self) -> Vec<PathBuf> {
        let lsp = self
            .lsp_diagnostics
            .keys()
            .filter_map(|uri| path_of_uri(uri));
        self.errors.keys().cloned().chain(lsp).collect()
    }

    fn settle(session: &Session<Self>, pins: &[Pin]) -> Result<(), String> {
        settle(session, pins)
    }

    fn barrier(session: &Session<Self>) -> Result<(), String> {
        let id = session.next_id();
        {
            let mut writer = session.writer.lock();
            let stdin = writer
                .as_mut()
                .ok_or("the analysis server's stdin is closed")?;
            let line = json!({"id": id, "method": "server.getVersion"});
            write(stdin, line.to_string().as_bytes())
                .map_err(|error| format!("the analysis server took no request: {error}"))?;
        }
        let mut state = session.wait(Instant::now() + SETTLE, |state| {
            state.wire.responses.contains_key(&id)
        })?;
        state
            .wire
            .responses
            .remove(&id)
            .expect("waited for")
            .map(drop)
    }

    fn offload_refusal(&self) -> Option<String> {
        None
    }

    const OVERLAY_AFTER: bool = false;

    fn set_options(state: &mut State<Self>, path: &Path, text: &str) -> Vec<u8> {
        let files = json!({ state.wire.spell(path): {"type": "add", "content": text} });
        own_request("analysis.updateContent", json!({ "files": files }))
    }

    fn withdraw(state: &mut State<Self>, path: &Path, id: &str) -> Vec<Vec<u8>> {
        let held = state
            .docs
            .get(&path.display().to_string())
            .and_then(|doc| String::from_utf16(&doc.text).ok());
        let change = match held {
            Some(text) => json!({"type": "add", "content": text}),
            None => json!({"type": "remove"}),
        };
        let files = json!({ state.wire.spell(path): change });
        vec![
            own_request("analysis.updateContent", json!({ "files": files })),
            Self::reanalyze(id),
        ]
    }

    fn reanalyze(id: &str) -> Vec<u8> {
        json!({"id": id, "method": "analysis.reanalyze"})
            .to_string()
            .into_bytes()
    }

    fn publish(state: &mut State<Self>, path: &Path) -> Option<Vec<u8>> {
        publish(state, path)
    }

    /// `EditGetFixesHandler.handle`: the plugins' `AnalysisErrorFixes`
    /// appended to the server's; `EditGetAssistsHandler.handle`: the
    /// plugins' changes sorted by priority, ascending, appended.
    fn merge(
        state: &Mutex<State<Self>>,
        id: &str,
        response: &[u8],
        results: Vec<Option<Value>>,
    ) -> Option<Vec<u8>> {
        let mut state = state.lock();
        let method = state.wire.asks.remove(id)?;
        let mut message: Value = serde_json::from_slice(response).ok()?;
        let mut plugin = results.into_iter().next().flatten()?;
        respell(&state.wire, &mut plugin);
        let result = message.get_mut("result")?;
        if method == "edit.getFixes" {
            // `ResultConverter.convertAnalysisErrorFixes`: each prioritized
            // change becomes its `change`.
            let converted = plugin["fixes"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|fixes| {
                    let changes: Vec<Value> = fixes["fixes"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|fix| fix["change"].clone())
                        .collect();
                    json!({"error": fixes["error"], "fixes": changes})
                });
            let fixes = result.get_mut("fixes")?.as_array_mut()?;
            fixes.extend(converted);
        } else {
            let mut changes = plugin["assists"].as_array().cloned().unwrap_or_default();
            // A stable sort; Dart's is one at these sizes.
            changes.sort_by_key(|change| change["priority"].as_i64().unwrap_or(0));
            let assists = result.get_mut("assists")?.as_array_mut()?;
            assists.extend(changes.into_iter().map(|change| change["change"].clone()));
        }
        Some(message.to_string().into_bytes())
    }

    fn collect(
        state: &Mutex<State<Self>>,
        version: &Version,
        aims: &[Aim],
        texts: &HashMap<PathBuf, Vec<u16>>,
    ) -> Result<Vec<(String, Vec<Row>)>, String> {
        let state = state.lock();
        let legacy = &state.wire;
        if legacy.lsp_diagnostics.is_empty() {
            let lists: Vec<(PathBuf, Box<RawValue>)> = legacy
                .errors
                .iter()
                .filter(|(path, _)| covered(path, aims))
                .map(|(path, list)| (path.clone(), list.clone()))
                .collect();
            drop(state);
            return lists
                .iter()
                .map(|(path, list)| {
                    let file = path.to_str().ok_or("a path that is not UTF-8")?;
                    Ok((file.to_owned(), rows_of(path, list)?))
                })
                .collect();
        }
        if !legacy.errors.is_empty() {
            return Err("the server published both analysis.errors and LSP diagnostics".into());
        }
        let published: HashMap<String, Vec<Value>> = legacy
            .lsp_diagnostics
            .iter()
            .filter(|(uri, _)| path_of_uri(uri).is_some_and(|path| covered(&path, aims)))
            .map(|(uri, list)| (uri.clone(), list.clone()))
            .collect();
        drop(state);
        proxy::rebuild(&published, version, aims, texts)
    }
}

/// What the IDE's request tells: its subscriptions and capabilities, its
/// roots, its overlays.
fn observe_ide(state: &mut State<Legacy>, message: &Value) -> Effect {
    let params = &message["params"];
    match message["method"].as_str() {
        Some("server.setSubscriptions") => {
            let status = params["subscriptions"]
                .as_array()
                .is_some_and(|list| list.iter().any(|item| item == "STATUS"));
            if state.wire.status && !status {
                state.refuse("the IDE unsubscribed from the server's status");
            }
            state.wire.status = status;
        }
        Some("server.setClientCapabilities") => {
            state.wire.uris = params["supportsUris"] == true;
        }
        Some("server.shutdown") => return Effect::Shutdown,
        Some("analysis.reanalyze") => {
            // The server rebuilds its contexts after the response, with
            // no event marking the rebuilt analysis.
            state.refuse("the IDE asked for a reanalysis");
        }
        Some("analysis.setAnalysisRoots") => return roots(state, message),
        Some("analysis.updateContent") => {
            state.edits += 1;
            for (spelled, change) in params["files"].as_object().into_iter().flatten() {
                if let Err(error) = overlay(state, spelled, change) {
                    state.refuse(format!("an IDE overlay could not be followed: {error}"));
                }
            }
            return offload_overlays(state, message);
        }
        Some("analysis.setPriorityFiles") => {
            if let Some(offload) = &state.offload {
                let files = params["files"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|file| file.as_str().and_then(|file| state.wire.path(file)))
                    .collect();
                offload.priority(files);
            }
        }
        Some("edit.getFixes") => return edit_request(state, message, "edit.getFixes"),
        Some("edit.getAssists") => return edit_request(state, message, "edit.getAssists"),
        _ => {}
    }
    Effect::Forward
}

/// `analysis.setAnalysisRoots`: the first one is the session's, and the
/// baseline goes before it (the server reads no workspace file before it
/// has roots); a later one that changes them refuses for good.
fn roots(state: &mut State<Legacy>, message: &Value) -> Effect {
    let params = &message["params"];
    let mut decode = |key: &str| -> Vec<PathBuf> {
        let mut paths = Vec::new();
        for spelled in params[key].as_array().into_iter().flatten() {
            match spelled
                .as_str()
                .and_then(|spelled| state.wire.path(spelled))
            {
                Some(path) => paths.push(path),
                None => state.refuse(format!("an unreadable analysis root {spelled}")),
            }
        }
        paths.sort();
        paths.dedup();
        paths
    };
    let (included, excluded) = (decode("included"), decode("excluded"));
    if params["packageRoots"]
        .as_object()
        .is_some_and(|roots| !roots.is_empty())
    {
        state.refuse("the IDE maps package roots");
    }
    if let Some(first) = &state.wire.roots {
        if *first != (included, excluded) {
            state.refuse("the IDE's analysis roots changed");
        }
        return Effect::Forward;
    }
    if !state.wire.status {
        state.refuse("the IDE set its roots before subscribing to the server's status");
    }
    // One root: the server's contexts over several (or nested) roots are
    // not the one root `dart analyze` and the resident server analyze.
    if included.len() != 1 {
        state.refuse(format!("the IDE set {} analysis roots", included.len()));
    }
    state.wire.roots = Some((included.clone(), excluded.clone()));
    state.wire.roots_pending = Some(id_key(&message["id"]));
    state.wire.roots_idle = state.wire.idle;
    Effect::Baseline {
        roots: included,
        excluded,
    }
}

/// One overlay change, as `LegacyAnalysisServer.updateContent` applies
/// it.
fn overlay(state: &mut State<Legacy>, spelled: &str, change: &Value) -> Result<(), String> {
    let path = state
        .wire
        .path(spelled)
        .ok_or_else(|| format!("an unreadable file {spelled}"))?;
    let key = path.display().to_string();
    match change["type"].as_str() {
        Some("add") => {
            let content = change["content"].as_str().ok_or("an add without content")?;
            state.docs.insert(
                key,
                Doc {
                    path: Some(path),
                    text: content.encode_utf16().collect(),
                },
            );
        }
        Some("change") => {
            let doc = state
                .docs
                .get_mut(&key)
                .ok_or("a change to a file with no overlay")?;
            let edits = change["edits"].as_array().ok_or("a change without edits")?;
            text::apply_edits(&mut doc.text, edits)?;
        }
        Some("remove") => {
            state.docs.remove(&key);
        }
        _ => return Err(format!("an unknown overlay change {change}")),
    }
    Ok(())
}

/// The IDE's overlays for the plugin sidecar: each file's text after the
/// change (`LegacyAnalysisServer.updateContent` hands the plugins the
/// same change), and the options file's change rewritten for the server
/// as an add of its text with the plugins blanked (the server must not
/// start the plugins the sidecar runs): the IDE's
/// text after the change, or the disk's when it removed its overlay.
fn offload_overlays(state: &mut State<Legacy>, message: &Value) -> Effect {
    let Some(offload) = state.offload.clone() else {
        return Effect::Forward;
    };
    let options = offload.admitted.plan.options.clone();
    let mut rewritten = message.clone();
    let mut rewrite = false;
    for (spelled, _) in message["params"]["files"].as_object().into_iter().flatten() {
        let Some(path) = state.wire.path(spelled) else {
            continue;
        };
        let text = state
            .docs
            .get(&path.display().to_string())
            .and_then(|doc| String::from_utf16(&doc.text).ok());
        offload.overlay(path.clone(), text.clone());
        if path != options {
            continue;
        }
        let real = text
            .or_else(|| proxy::read_stable(&path).and_then(|bytes| String::from_utf8(bytes).ok()));
        match real.as_deref().and_then(super::offload::blanked) {
            Some(blanked) => {
                rewritten["params"]["files"][spelled.as_str()] =
                    json!({"type": "add", "content": blanked});
                rewrite = true;
            }
            None => {
                state.fallback = Some("the options file's plugins can no longer be blanked".into());
                return Effect::Forward;
            }
        }
    }
    if rewrite {
        Effect::Rewrite(rewritten.to_string().into_bytes())
    } else {
        Effect::Forward
    }
}

/// `edit.getFixes` / `edit.getAssists` the sidecar answers too, with
/// the same parameters (`EditGetFixesHandler` / `EditGetAssistsHandler`
/// broadcast them to the plugins as they came).
fn edit_request(state: &mut State<Legacy>, message: &Value, method: &'static str) -> Effect {
    if !state
        .offload
        .as_ref()
        .is_some_and(|offload| offload.ready())
    {
        return Effect::Forward;
    }
    let params = &message["params"];
    let (Some(path), Some(offset)) = (
        params["file"]
            .as_str()
            .and_then(|file| state.wire.path(file)),
        params["offset"]
            .as_u64()
            .and_then(|n| u32::try_from(n).ok()),
    ) else {
        return Effect::Forward;
    };
    let request = if method == "edit.getFixes" {
        Offload::fixes_params(&path, offset)
    } else {
        let length = params["length"]
            .as_u64()
            .and_then(|n| u32::try_from(n).ok());
        Offload::assists_params(&path, offset, length.unwrap_or(0))
    };
    let id = id_key(&message["id"]);
    state.held.insert(id.clone(), None);
    state.wire.asks.insert(id.clone(), method);
    Effect::Ask {
        id,
        requests: vec![(method, request)],
    }
}

/// Rewrites every `file` of a plugin result into the client's spelling
/// (the server converts its results with `clientUriConverter`).
fn respell(legacy: &Legacy, value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, value) in map.iter_mut() {
                match value {
                    Value::String(file) if key == "file" => {
                        *file = legacy.spell(Path::new(file.as_str()));
                    }
                    _ => respell(legacy, value),
                }
            }
        }
        Value::Array(list) => list.iter_mut().for_each(|value| respell(legacy, value)),
        _ => {}
    }
}

/// The `analysis.errors` the IDE gets for `path`: the server's list,
/// then the sidecar's (`AbstractNotificationManager.recordAnalysisErrors`
/// sends the merged list on either side's change, always).
fn publish(state: &mut State<Legacy>, path: &Path) -> Option<Vec<u8>> {
    let mut list: Vec<Value> = match state.wire.errors.get(path) {
        Some(raw) => serde_json::from_str(raw.get()).ok()?,
        None => Vec::new(),
    };
    if let Some(raw) = state.plugins.get(path) {
        let mut plugin: Value = serde_json::from_str(raw.get()).ok()?;
        respell(&state.wire, &mut plugin);
        list.extend(plugin.as_array().cloned().unwrap_or_default());
    }
    let message = json!({"event": "analysis.errors",
        "params": {"file": state.wire.spell(path), "errors": list}});
    Some(message.to_string().into_bytes())
}

/// One file's `analysis.errors`, kept under its path.
fn errors_of(state: &mut State<Legacy>, params: ErrorsParams<'_>) {
    match server_path(&params.file) {
        Some(path) => {
            state.wire.errors.insert(path, params.errors.to_owned());
        }
        None => state.refuse(format!("an unreadable error file {}", params.file)),
    }
}

/// The rows of `file`'s kept list, every file named as a path.
fn rows_of(file: &Path, list: &RawValue) -> Result<Vec<Row>, String> {
    let named: Arc<str> = file.to_str().ok_or("a path that is not UTF-8")?.into();
    let mut rows: Vec<Row> = serde_json::from_str(list.get())
        .map_err(|error| format!("unreadable analysis.errors for {}: {error}", file.display()))?;
    for row in &mut rows {
        row.location.file = Arc::clone(&named);
        for context in &mut row.context_messages {
            let at = server_path(&context.location.file)
                .and_then(|path| path.to_str().map(Arc::<str>::from))
                .ok_or_else(|| format!("an unreadable context file {}", context.location.file))?;
            context.location.file = at;
        }
    }
    Ok(rows)
}

/// What the server's message tells; whether the IDE gets it.
fn observe_server(state: &mut State<Legacy>, message: &Value) -> bool {
    let params = &message["params"];
    match message["event"].as_str() {
        Some("server.status") => {
            if let Some(analyzing) = params["analysis"]["isAnalyzing"].as_bool() {
                state.wire.analyzing = analyzing;
                if analyzing {
                    state.wire.busy += 1;
                } else {
                    state.wire.idle += 1;
                }
                if state.wire.settled_first() {
                    state.idle();
                }
            }
        }
        Some("analysis.flushResults") => {
            for file in params["files"].as_array().into_iter().flatten() {
                if let Some(path) = file.as_str().and_then(server_path) {
                    state.wire.errors.remove(&path);
                }
            }
        }
        Some(event @ ("server.error" | "server.pluginError")) => {
            state.refuse(format!(
                "{event}: {}",
                params["message"].as_str().unwrap_or_default()
            ));
        }
        Some("lsp.notification") => {
            let notification = &params["lspNotification"];
            if notification["method"] == "textDocument/publishDiagnostics"
                && let Some(uri) = notification["params"]["uri"].as_str()
            {
                match notification["params"]["diagnostics"].as_array() {
                    Some(list) if !list.is_empty() => {
                        state
                            .wire
                            .lsp_diagnostics
                            .insert(uri.to_owned(), list.clone());
                    }
                    _ => {
                        state.wire.lsp_diagnostics.remove(uri);
                    }
                }
            }
        }
        Some(_) => {}
        None => {
            let Some(id) = message.get("id") else {
                return true;
            };
            if let Some(own) = id.as_str()
                && own.starts_with(ID_PREFIX)
            {
                let answered = match message.get("error") {
                    None => Ok(state.wire.mark()),
                    Some(error) => Err(format!("the server refused a pin: {error}")),
                };
                state.wire.responses.insert(own.to_owned(), answered);
                return false;
            }
            if state.wire.roots_pending.as_deref() == Some(id_key(id).as_str()) {
                state.wire.roots_pending = None;
                if message.get("error").is_some() {
                    state.refuse("the server refused the IDE's analysis roots");
                } else {
                    state.wire.roots_answered = true;
                    if state.wire.settled_first() {
                        state.idle();
                    }
                }
            }
        }
    }
    true
}

/// Pins `pins` (see the module docs) and waits for the first idle past
/// the remove's response.
fn settle(session: &Session<Legacy>, pins: &[Pin]) -> Result<(), String> {
    let deadline = Instant::now() + SETTLE;
    // The writer lock is the IDE's too: many pins go in chunks, the IDE's
    // messages between them, each chunk filtered by the overlays as they
    // stand when it is written.
    let mut sent = Vec::new();
    for chunk in proxy::chunks(pins) {
        let mut writer = session.writer.lock();
        let stdin = writer
            .as_mut()
            .ok_or("the analysis server's stdin is closed")?;
        let state = session.state.lock();
        // The IDE's own overlays are its to keep: a file it took over
        // since the query chose its pins is not pinned. (Its overlay
        // added the file to its context: `updateContent` adds every file
        // it touches, `addFile`, so a moved file needs no pin of ours.)
        let pins: Vec<&Pin> = chunk.iter().filter(|pin| !state.open(&pin.path)).collect();
        if pins.is_empty() {
            continue;
        }
        // A file that vanished is added empty, then re-read: absent.
        let files = |change: &dyn Fn(&str) -> Value| -> serde_json::Map<String, Value> {
            pins.iter()
                .map(|pin| {
                    (
                        state.wire.spell(&pin.path),
                        change(pin.text.as_deref().unwrap_or_default()),
                    )
                })
                .collect()
        };
        let added = files(&|text| json!({"type": "add", "content": text}));
        let removed = files(&|_| json!({"type": "remove"}));
        drop(state);
        let (add, remove) = (session.next_id(), session.next_id());
        for (id, files) in [(&add, added), (&remove, removed)] {
            let line = json!({"id": id, "method": "analysis.updateContent",
                "params": {"files": files}});
            write(stdin, line.to_string().as_bytes())
                .map_err(|error| format!("the analysis server took no pin: {error}"))?;
        }
        sent.push((add, remove));
    }
    if sent.is_empty() {
        return Err("the IDE took over every file to pin".into());
    }
    // The server answers in order: the last remove's response follows
    // every pin.
    let mark = {
        let mut state = session.wait(deadline, |state| {
            sent.iter()
                .all(|(_, remove)| state.wire.responses.contains_key(remove))
        })?;
        let mut mark = None;
        for (add, remove) in &sent {
            let added = state.wire.responses.remove(add);
            let removed = state.wire.responses.remove(remove).expect("waited for");
            added.ok_or("the pin's add went unanswered")??;
            mark = Some(removed?);
        }
        mark.expect("one chunk sent")
    };
    // The change gives the scheduler work: a server idle at the response
    // turns busy within its event-loop latency, or something is off.
    if !mark.analyzing {
        let grace = deadline.min(Instant::now() + CYCLE_GRACE);
        drop(
            session
                .wait(grace, |state| state.wire.busy > mark.busy)
                .map_err(|_| "no analysis followed the pin".to_owned())?,
        );
    }
    let state = session.wait(deadline, |state| {
        state.wire.idle > mark.idle && !state.wire.analyzing
    })?;
    #[cfg(test)]
    tests::SETTLES.lock().push((
        mark,
        state.wire.busy - mark.busy,
        state.wire.idle - mark.idle,
    ));
    drop(state);
    Ok(())
}

#[cfg(test)]
pub(super) mod tests {
    use std::io::BufReader;
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    use super::*;
    use crate::ide::proxy::run_with;
    use crate::ide::proxy::tests::{common_cases, refusals, register_folder};
    use crate::report::Report;
    use crate::support::Sdk;

    #[test]
    fn lines_frame_and_a_tail_is_garbage() {
        let mut reader = BufReader::new(&b"{\"a\":1}\n{}\r\n\npartial"[..]);
        assert_eq!(
            read(&mut reader).expect("read"),
            Frame::Message(b"{\"a\":1}".to_vec())
        );
        assert_eq!(
            read(&mut reader).expect("read"),
            Frame::Message(b"{}\r".to_vec())
        );
        assert_eq!(read(&mut reader).expect("read"), Frame::Message(Vec::new()));
        assert_eq!(
            read(&mut reader).expect("read"),
            Frame::Garbage(b"partial".to_vec())
        );
        assert_eq!(read(&mut reader).expect("read"), Frame::Eof);
        let mut out = Vec::new();
        write(&mut out, b"{}\r").expect("write");
        assert_eq!(out, b"{}\r\n", "bytes go out as they came");
    }

    #[test]
    fn the_protocol_and_its_whitelist() {
        let args = |list: &[&str]| list.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
        let jetbrains = args(&[
            "language-server",
            "--client-id=IntelliJ-IDEA",
            "--client-version=2025.1",
            "--protocol=analyzer",
            "--suppress-analytics",
        ]);
        assert!(speaks(&jetbrains));
        let (argv, odd) = server_args(&jetbrains);
        assert_eq!(argv, jetbrains, "language-server is not repeated");
        assert!(odd.is_empty());
        let (_, odd) = server_args(&args(&[
            "language-server",
            "--protocol=analyzer",
            "--enable-experiment=x",
        ]));
        assert_eq!(odd, ["--enable-experiment=x"]);
        assert!(!speaks(&args(&["--lsp", "--client-id=VS-Code"])));
        assert!(!speaks(&args(&["language-server", "--protocol=lsp"])));
        assert!(!speaks(&args(&["--protocol=analyzer"])));
    }

    #[test]
    fn paths_follow_the_clients_spelling() {
        let mut legacy = Legacy::default();
        assert_eq!(legacy.path("/w/a.dart"), Some("/w/a.dart".into()));
        assert_eq!(legacy.path("file:///w/a.dart"), None, "a path is expected");
        for bad in [
            "w/a.dart",
            "/w/../a.dart",
            "/w/./a.dart",
            "/w//a.dart",
            "/w/",
        ] {
            assert_eq!(legacy.path(bad), None, "{bad}");
        }
        legacy.uris = true;
        assert_eq!(
            legacy.path("file:///w/a%20b.dart"),
            Some("/w/a b.dart".into())
        );
        assert_eq!(legacy.path("/w/a.dart"), None, "a URI is expected");
        assert_eq!(
            legacy.spell(Path::new("/w/a b.dart")),
            "file:///w/a%20b.dart"
        );
        assert_eq!(
            server_path("file:///w/a%20b.dart"),
            Some("/w/a b.dart".into())
        );
        assert_eq!(server_path("/w/a.dart"), Some("/w/a.dart".into()));
    }

    fn request(id: &str, method: &str, params: Value) -> Value {
        json!({"id": id, "method": method, "params": params})
    }

    fn feed_ide(state: &mut State<Legacy>, message: &Value) -> Effect {
        let state_lock = Mutex::new(std::mem::take(state));
        let effect = Legacy::ide_message(&state_lock, message.to_string().as_bytes());
        *state = state_lock.into_inner();
        effect
    }

    fn feed_server(state: &mut State<Legacy>, message: &Value) -> bool {
        let state_lock = Mutex::new(std::mem::take(state));
        let forward = Legacy::server_message(&state_lock, message.to_string().as_bytes());
        *state = state_lock.into_inner();
        forward
    }

    fn status(analyzing: bool) -> Value {
        json!({"event": "server.status", "params": {"analysis": {"isAnalyzing": analyzing}}})
    }

    /// JetBrains' start: status, URIs, one root (and its `.idea`), the
    /// roots answered, the first analysis.
    fn started() -> State<Legacy> {
        let mut state = State::default();
        feed_ide(
            &mut state,
            &request(
                "1",
                "server.setSubscriptions",
                json!({"subscriptions": ["STATUS"]}),
            ),
        );
        feed_ide(
            &mut state,
            &request(
                "2",
                "server.setClientCapabilities",
                json!({"requests": ["openUrlRequest"], "supportsUris": true}),
            ),
        );
        let effect = feed_ide(
            &mut state,
            &request(
                "3",
                "analysis.setAnalysisRoots",
                json!({"included": ["file:///w"], "excluded": ["file:///w/.idea"]}),
            ),
        );
        assert_eq!(
            effect,
            Effect::Baseline {
                roots: vec!["/w".into()],
                excluded: vec!["/w/.idea".into()]
            }
        );
        register_folder(&mut state, "/w");
        assert!(feed_server(&mut state, &status(true)));
        assert!(feed_server(&mut state, &json!({"id": "3", "result": {}})));
        assert_eq!(state.first_idle, None, "busy");
        feed_server(&mut state, &status(false));
        assert!(state.first_idle.is_some());
        state
    }

    /// Each admission rule refuses on its own.
    #[test]
    fn the_admission_matrix() {
        assert_eq!(refusals(&started(), "/w"), Vec::<String>::new());
        let mut cases = common_cases::<Legacy>();
        let roots = |included: Value, excluded: Value| {
            request(
                "9",
                "analysis.setAnalysisRoots",
                json!({"included": included, "excluded": excluded}),
            )
        };
        let legacy: Vec<(&str, Box<dyn Fn(&mut State<Legacy>)>)> = vec![
            (
                "roots changed",
                Box::new(move |s| {
                    feed_ide(s, &roots(json!(["file:///w"]), json!([])));
                }),
            ),
            (
                "unsubscribed",
                Box::new(|s| {
                    feed_ide(
                        s,
                        &request("9", "server.setSubscriptions", json!({"subscriptions": []})),
                    );
                }),
            ),
            (
                "reanalyze",
                Box::new(|s| {
                    feed_ide(s, &request("9", "analysis.reanalyze", json!({})));
                }),
            ),
            (
                "server error",
                Box::new(|s| {
                    feed_server(
                        s,
                        &json!({"event": "server.error",
                            "params": {"isFatal": false, "message": "boom", "stackTrace": ""}}),
                    );
                }),
            ),
            (
                "unfollowable change",
                Box::new(|s| {
                    feed_ide(
                        s,
                        &request(
                            "9",
                            "analysis.updateContent",
                            json!({"files": {"file:///w/a.dart": {"type": "change",
                                "edits": [{"offset": 0, "length": 0, "replacement": "x"}]}}}),
                        ),
                    );
                }),
            ),
            (
                "unnormalized overlay",
                Box::new(|s| {
                    feed_ide(
                        s,
                        &request(
                            "9",
                            "analysis.updateContent",
                            json!({"files": {"file:///w/../a.dart": {"type": "add", "content": ""}}}),
                        ),
                    );
                }),
            ),
        ];
        cases.extend(legacy);
        for (name, mutate) in cases {
            let mut state = started();
            mutate(&mut state);
            assert!(!refusals(&state, "/w").is_empty(), "{name}");
        }
        // The same roots again are no change (the server ignores them too).
        let mut state = started();
        feed_ide(
            &mut state,
            &roots(json!(["file:///w"]), json!(["file:///w/.idea"])),
        );
        assert!(refusals(&state, "/w").is_empty());

        let fresh = |subscribe: bool, included: Value| {
            let mut state = State::<Legacy>::default();
            if subscribe {
                feed_ide(
                    &mut state,
                    &request(
                        "1",
                        "server.setSubscriptions",
                        json!({"subscriptions": ["STATUS"]}),
                    ),
                );
            }
            feed_ide(&mut state, &roots(included, json!([])));
            state
        };
        assert!(
            !fresh(false, json!(["/w"])).refusals.is_empty(),
            "no status"
        );
        assert!(fresh(true, json!(["/w"])).refusals.is_empty());
        assert!(
            !fresh(true, json!(["/w", "/v"])).refusals.is_empty(),
            "two roots"
        );
        assert!(!fresh(true, json!([])).refusals.is_empty(), "no root");
        assert!(
            !fresh(true, json!(["file:///w"])).refusals.is_empty(),
            "a URI without supportsUris"
        );
        let mut refused_roots = fresh(true, json!(["/w"]));
        feed_server(
            &mut refused_roots,
            &json!({"id": "9", "error": {"code": "INVALID_FILE_PATH_FORMAT", "message": "x"}}),
        );
        assert!(!refused_roots.refusals.is_empty(), "refused roots");
        assert!(
            refusals(&State::<Legacy>::default(), "/w")
                .iter()
                .any(|reason| reason.contains("no analysis roots"))
        );
    }

    /// Overlays follow add, change (source edits) and remove, keyed by
    /// path whatever the spelling.
    #[test]
    fn overlays_follow_add_change_remove() {
        let mut state = started();
        let update = |files: Value| request("u", "analysis.updateContent", json!({"files": files}));
        feed_ide(
            &mut state,
            &update(json!({"file:///w/a%20b.dart": {"type": "add", "content": "ab😀\n"}})),
        );
        feed_ide(
            &mut state,
            &update(json!({"file:///w/a%20b.dart": {"type": "change", "edits": [
                {"offset": 2, "length": 2, "replacement": "c"},
                {"offset": 0, "length": 1, "replacement": "", "id": "e"}]}})),
        );
        let doc = &state.docs["/w/a b.dart"];
        assert_eq!(doc.path.as_deref(), Some(Path::new("/w/a b.dart")));
        assert_eq!(String::from_utf16(&doc.text).expect("UTF-16"), "bc\n");
        assert!(state.open(Path::new("/w/a b.dart")));
        feed_ide(
            &mut state,
            &update(json!({"file:///w/a%20b.dart": {"type": "remove"}})),
        );
        assert!(state.docs.is_empty());
        assert_eq!(state.edits, 3);
        assert!(state.refusals.is_empty());
    }

    /// `analysis.errors` lands as rows with path spellings, empty lists
    /// kept (they name analyzed files); flushes drop files; the IDE still
    /// gets every notification.
    #[test]
    fn errors_land_as_rows() {
        let mut state = started();
        let row = |file: &str| {
            json!({"severity": "ERROR", "type": "COMPILE_TIME_ERROR",
            "location": {"file": file, "offset": 7, "length": 3, "startLine": 2,
                "startColumn": 5, "endLine": 2, "endColumn": 8},
            "message": "boom", "code": "e1", "hasFix": false,
            "contextMessages": [{"message": "here", "location": {"file": "file:///w/b%20c.dart",
                "offset": 0, "length": 1, "startLine": 1, "startColumn": 1,
                "endLine": 1, "endColumn": 2}}]})
        };
        let errors = |file: &str, list: Value| json!({"event": "analysis.errors", "params": {"file": file, "errors": list}});
        assert!(feed_server(
            &mut state,
            &errors("file:///w/a.dart", json!([row("file:///w/a.dart")]))
        ));
        assert!(feed_server(
            &mut state,
            &errors("file:///w/b%20c.dart", json!([]))
        ));
        let rows = rows_of(
            Path::new("/w/a.dart"),
            &state.wire.errors[Path::new("/w/a.dart")],
        )
        .expect("rows");
        assert_eq!(&*rows[0].location.file, "/w/a.dart");
        assert_eq!(&*rows[0].context_messages[0].location.file, "/w/b c.dart");
        assert_eq!(rows[0].code, "e1");
        let mut reported = state.wire.reported();
        reported.sort();
        assert_eq!(reported, [PathBuf::from("/w/a.dart"), "/w/b c.dart".into()]);
        let collected = Legacy::collect(
            &Mutex::new(std::mem::take(&mut state)),
            &Version(3, 12, 2),
            &[Aim::File("/w/a.dart".into())],
            &HashMap::default(),
        )
        .expect("rows");
        assert_eq!(collected.len(), 1);
        assert_eq!(collected[0].0, "/w/a.dart");

        let mut state = started();
        feed_server(&mut state, &errors("/w/a.dart", json!([row("/w/a.dart")])));
        feed_server(
            &mut state,
            &json!({"event": "analysis.flushResults", "params": {"files": ["/w/a.dart"]}}),
        );
        assert!(state.wire.errors.is_empty());
        feed_server(&mut state, &errors("/w/a.dart", json!([{"severity": 1}])));
        let unreadable = Legacy::collect(
            &Mutex::new(state),
            &Version(3, 12, 2),
            &[Aim::Dir("/w".into())],
            &HashMap::default(),
        );
        assert!(unreadable.is_err(), "unreadable rows refuse the query");
    }

    /// 3.14+ LSP diagnostics over the classic protocol are kept per URI.
    #[test]
    fn lsp_diagnostics_are_stored() {
        let mut state = started();
        let publish = |list: Value| {
            json!({"event": "lsp.notification", "params": {"lspNotification": {
                "jsonrpc": "2.0", "method": "textDocument/publishDiagnostics",
                "params": {"uri": "file:///w/a.dart", "diagnostics": list}}}})
        };
        assert!(feed_server(&mut state, &publish(json!([{"code": "x"}]))));
        assert_eq!(state.wire.lsp_diagnostics["file:///w/a.dart"].len(), 1);
        feed_server(&mut state, &publish(json!([])));
        assert!(state.wire.lsp_diagnostics.is_empty());
    }

    /// Responses to the proxy's pins never reach the IDE and mark the
    /// status counters; the IDE's own responses flow.
    #[test]
    fn own_responses_are_swallowed() {
        let mut state = started();
        feed_server(&mut state, &status(true));
        assert!(!feed_server(
            &mut state,
            &json!({"id": "dartq-4", "result": {}})
        ));
        assert_eq!(
            state.wire.responses["dartq-4"],
            Ok(Mark {
                busy: 2,
                idle: 1,
                analyzing: true
            })
        );
        assert!(!feed_server(
            &mut state,
            &json!({"id": "dartq-5", "error": {"code": "X", "message": "m"}})
        ));
        assert!(state.wire.responses["dartq-5"].is_err());
        assert!(feed_server(
            &mut state,
            &json!({"id": "12", "result": {"version": "1.39.0"}})
        ));
    }

    /// `started()` with the plugins of `root` moved to an idle sidecar.
    fn offloaded(root: &Path) -> State<Legacy> {
        let mut state = started();
        state.offload = Some(super::super::offload::Offload::idle(
            &root.join("analysis_options.yaml"),
            &[root.to_str().expect("UTF-8")],
            &[],
        ));
        state
    }

    /// The IDE's overlays of the options file reach the server as adds of
    /// the text blanked (a change as its result, a remove as the disk's
    /// text); other files in the same request pass as they came.
    #[test]
    fn options_overlays_reach_the_server_blanked() {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = std::fs::canonicalize(tmp.path()).expect("real");
        let options = root.join("analysis_options.yaml");
        let disk = "plugins:\n  p: ^1.0.0\n";
        std::fs::write(&options, disk).expect("write");
        let mut state = offloaded(&root);
        let spelled = file_uri(&options);
        let other = file_uri(&root.join("lib/a.dart"));
        let update = |files: Value| request("u", "analysis.updateContent", json!({"files": files}));
        let text = "plugins:\n  p: ^1.0.0\nlinter: {}\n";
        let rewritten = |effect: Effect| match effect {
            Effect::Rewrite(bytes) => serde_json::from_slice::<Value>(&bytes).expect("JSON"),
            other => panic!("not rewritten: {other:?}"),
        };
        let added = rewritten(feed_ide(
            &mut state,
            &update(json!({&spelled: {"type": "add", "content": text},
                &other: {"type": "add", "content": "int a = 0;\n"}})),
        ));
        let files = &added["params"]["files"];
        assert_eq!(
            files[&spelled]["content"],
            super::super::offload::blanked(text).expect("blank")
        );
        assert_eq!(files[&other]["content"], "int a = 0;\n");
        assert_eq!(added["id"], "u");
        let changed = rewritten(feed_ide(
            &mut state,
            &update(json!({&spelled: {"type": "change", "edits":
                [{"offset": 0, "length": 0, "replacement": "# c\n"}]}})),
        ));
        assert_eq!(changed["params"]["files"][&spelled]["type"], "add");
        let held =
            String::from_utf16(&state.docs[&options.display().to_string()].text).expect("UTF-16");
        assert!(held.starts_with("# c\n"));
        let removed = rewritten(feed_ide(
            &mut state,
            &update(json!({&spelled: {"type": "remove"}})),
        ));
        assert_eq!(
            removed["params"]["files"][&spelled]["content"],
            super::super::offload::blanked(disk).expect("blank")
        );
        assert_eq!(
            feed_ide(&mut state, &update(json!({&other: {"type": "remove"}}))),
            Effect::Forward
        );
        let frames: Vec<Value> = Legacy::withdraw(&mut state, &options, "dartq-3")
            .iter()
            .map(|frame| serde_json::from_slice(frame).expect("JSON"))
            .collect();
        assert_eq!(
            frames[0]["params"]["files"][&spelled],
            json!({"type": "remove"})
        );
        assert_eq!(
            frames[1],
            json!({"id": "dartq-3", "method": "analysis.reanalyze"})
        );
    }

    /// `analysis.errors` of a file with plugin rows is replaced by the
    /// merged list — the server's rows, then the plugin's spelled as the
    /// client spells files; edit answers append the plugin's.
    #[test]
    fn errors_and_edits_merge_the_servers_way() {
        let mut state = offloaded(Path::new("/w"));
        let plugin = r#"[{"severity":"INFO","type":"LINT","location":{"file":"/w/a.dart","offset":1,"length":2,"startLine":1,"startColumn":2,"endLine":1,"endColumn":4},"message":"p","code":"plug","hasFix":true}]"#;
        state.plugins.insert(
            "/w/a.dart".into(),
            serde_json::value::RawValue::from_string(plugin.into()).expect("raw"),
        );
        let core = json!({"severity": "ERROR", "type": "COMPILE_TIME_ERROR",
            "location": {"file": "file:///w/a.dart", "offset": 0, "length": 1, "startLine": 1,
                "startColumn": 1, "endLine": 1, "endColumn": 2},
            "message": "c", "code": "core", "hasFix": false});
        let errors = json!({"event": "analysis.errors",
            "params": {"file": "file:///w/a.dart", "errors": [core]}});
        assert!(!feed_server(&mut state, &errors));
        let merged: Value =
            serde_json::from_slice(&state.outbox.pop().expect("merged")).expect("JSON");
        let list = merged["params"]["errors"].as_array().expect("list");
        assert_eq!(list[0]["code"], "core");
        assert_eq!(list[1]["code"], "plug");
        assert_eq!(list[1]["location"]["file"], "file:///w/a.dart");
        assert_eq!(merged["params"]["file"], "file:///w/a.dart");
        // Without plugin rows the server's line passes.
        state.plugins.clear();
        assert!(feed_server(&mut state, &errors));

        let lock = Mutex::new(std::mem::take(&mut state));
        lock.lock().wire.uris = true;
        lock.lock()
            .wire
            .asks
            .insert("\"f\"".into(), "edit.getFixes");
        let response = json!({"id": "f", "result": {"fixes": [{"error": {}, "fixes": []}]}});
        let fixes = json!({"fixes": [{"error": {"location": {"file": "/w/a.dart"}}, "fixes": [
            {"priority": 1, "change": {"message": "m", "edits": [{"file": "/w/a.dart", "edits": []}]}}]}]});
        let merged: Value = serde_json::from_slice(
            &Legacy::merge(
                &lock,
                "\"f\"",
                response.to_string().as_bytes(),
                vec![Some(fixes)],
            )
            .expect("merged"),
        )
        .expect("JSON");
        let all = merged["result"]["fixes"].as_array().expect("fixes");
        assert_eq!(all.len(), 2);
        assert_eq!(all[1]["fixes"][0]["edits"][0]["file"], "file:///w/a.dart");
        assert_eq!(all[1]["error"]["location"]["file"], "file:///w/a.dart");
        lock.lock()
            .wire
            .asks
            .insert("\"a\"".into(), "edit.getAssists");
        let response = json!({"id": "a", "result": {"assists": [{"message": "server"}]}});
        let assists = json!({"assists": [
            {"priority": 40, "change": {"message": "late"}},
            {"priority": 30, "change": {"message": "early"}}]});
        let merged: Value = serde_json::from_slice(
            &Legacy::merge(
                &lock,
                "\"a\"",
                response.to_string().as_bytes(),
                vec![Some(assists)],
            )
            .expect("merged"),
        )
        .expect("JSON");
        let titles: Vec<&str> = merged["result"]["assists"]
            .as_array()
            .expect("assists")
            .iter()
            .map(|change| change["message"].as_str().expect("message"))
            .collect();
        assert_eq!(titles, ["server", "early", "late"]);
        // No plugin answer in time: the server's response stands.
        lock.lock()
            .wire
            .asks
            .insert("\"n\"".into(), "edit.getAssists");
        assert!(Legacy::merge(&lock, "\"n\"", b"{}", vec![None]).is_none());
    }

    // ----- the live round trip -----

    /// Every settle's baseline and the busy and idle lines past it.
    pub(super) static SETTLES: Mutex<Vec<(Mark, u64, u64)>> = Mutex::new(Vec::new());

    /// A Dart SDK of a verified line (3.12, 3.13) and a fixture package,
    /// or `None` (skipped).
    pub(in crate::ide) fn live_fixture() -> Option<(PathBuf, Sdk, PathBuf)> {
        let Some(dart) = dartq_toolchain::find_dart(None) else {
            eprintln!("skipped: no dart");
            return None;
        };
        let Some(sdk) = Sdk::of_dart(&dart) else {
            match Sdk::root_of_dart(&dart) {
                Some(root) => eprintln!(
                    "skipped: Dart {} is not a verified line (a pre-release)",
                    std::fs::read_to_string(root.join("version"))
                        .unwrap_or_default()
                        .trim()
                ),
                None => eprintln!("skipped: no SDK behind {}", dart.display()),
            }
            return None;
        };
        if !<Legacy as Wire>::VERIFIED.contains(&(sdk.version.0, sdk.version.1)) {
            eprintln!("skipped: Dart {} is not a verified line", sdk.version);
            return None;
        }
        assert!(
            std::env::var_os("XDG_CACHE_HOME").is_some(),
            "run with XDG_CACHE_HOME set to a scratch directory"
        );
        // The fixture lives for the test process: the scratch cache holds it.
        let tmp = tempfile::tempdir().expect("tmp").keep();
        let root = std::fs::canonicalize(tmp).expect("real").join("fx");
        let write = |path: &str, text: &str| {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
            std::fs::write(path, text).expect("write");
        };
        write("pubspec.yaml", "name: fx\nenvironment:\n  sdk: ^3.8.0\n");
        write(
            "analysis_options.yaml",
            "linter:\n  rules:\n    - avoid_print\n    - prefer_final_locals\n",
        );
        write(
            ".dart_tool/package_config.json",
            r#"{"configVersion":2,"packages":[{"name":"fx","rootUri":"../","packageUri":"lib/","languageVersion":"3.8"}]}"#,
        );
        write(
            ".dart_tool/gen/hidden.dart",
            "int hidden = 'not analyzed';\n",
        );
        write("lib/a.dart", include_str!("testdata/a.dart"));
        write("lib/b.dart", "int bValue() => 1;\nclass B {}\n");
        Some((dart, sdk, root))
    }

    /// The resident path's report over `root`.
    pub(in crate::ide) fn oracle(sdk: &Sdk, root: &Path, aims: &[Aim]) -> Report {
        let launch = crate::server::Launch {
            sdk: sdk.clone(),
            packages: None,
        };
        let server =
            crate::server::Server::start(&launch, &[root.to_path_buf()], None, false, None, || {
                false
            })
            .expect("the resident server");
        let report = server.report_scoped(aims).expect("a report");
        server.shutdown();
        report
    }

    /// The first answer once the session registered and the IDE's first
    /// analysis is done.
    pub(in crate::ide) fn first_answer(
        ask: impl Fn() -> Result<Report, String>,
    ) -> Result<Report, String> {
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            match ask() {
                Err(reason)
                    if (reason.contains("first analysis")
                        || reason.starts_with("no IDE session"))
                        && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(200));
                }
                other => return other,
            }
        }
    }

    /// The live walk over files that appear and vanish, both protocols:
    /// each step's answer is what `oracle` reports over the tree; `held`
    /// asks while the IDE holds the file it names.
    pub(in crate::ide) fn moved_files_answer(
        root: &Path,
        ask: impl Fn() -> Result<Report, String>,
        oracle: impl Fn() -> Report,
        held: impl FnOnce(&str) -> Result<Report, String>,
    ) {
        let write = |path: &str, text: &str| std::fs::write(root.join(path), text).expect("write");
        let remove = |path: &str| std::fs::remove_file(root.join(path)).expect("remove");
        let codes = |report: &Report| -> Vec<String> {
            report.rows.iter().map(|row| row.code.clone()).collect()
        };

        // Asked at once, the pin outruns the server's own watcher; asked
        // after the oracle's run or a pause, the watcher came first.
        write("lib/c.dart", "int c = 'x';\n");
        let answer = ask().expect("a new file answers");
        assert_eq!(answer, oracle());

        // Deleted and created again at once: the deletion the server's
        // watcher may take in alone is handled ahead of the pin, which
        // adds the file back.
        remove("lib/c.dart");
        write("lib/c.dart", "int c = 'x'; String s = 1;\n");
        let started = Instant::now();
        let answer = ask().expect("a recreated file answers");
        eprintln!("delete and recreate answered in {:?}", started.elapsed());
        assert_eq!(answer, oracle());

        // Replaced by a rename (an editor's safe write, `sed -i`, a
        // checkout): answered with no wait of its own.
        for round in 0..3 {
            let tmp = root.join(format!("lib/.c.dart.{round}.tmp"));
            std::fs::write(&tmp, format!("int c = 'x'; String s{round} = {round};\n"))
                .expect("write");
            std::fs::rename(&tmp, root.join("lib/c.dart")).expect("replace");
            let started = Instant::now();
            let answer = ask().expect("a replaced file answers");
            eprintln!("atomic replace answered in {:?}", started.elapsed());
            assert_eq!(answer, oracle());
        }

        // Deleted and created again while the server analyzes other work.
        std::fs::create_dir_all(root.join("lib/busy")).expect("dir");
        for index in 0..80 {
            write(
                &format!("lib/busy/f{index}.dart"),
                &format!("import '../c.dart';\nint f{index} = c;\n"),
            );
        }
        remove("lib/c.dart");
        write("lib/c.dart", "int c = 0;\n");
        let answer = ask().expect("a file recreated under load answers");
        assert_eq!(answer, oracle());
        std::fs::remove_dir_all(root.join("lib/busy")).expect("rm");
        let answer = ask().expect("the load gone answers");
        assert_eq!(answer, oracle());

        // More files than one pin chunk carries, in and out.
        std::fs::create_dir_all(root.join("lib/bulk")).expect("dir");
        for index in 0..150 {
            write(&format!("lib/bulk/f{index}.dart"), "int f = 'f';\n");
        }
        let answer = ask().expect("a bulk of new files answers");
        assert_eq!(answer, oracle());
        std::fs::remove_dir_all(root.join("lib/bulk")).expect("rm");
        let answer = ask().expect("a bulk of vanished files answers");
        assert_eq!(answer, oracle());

        write("lib/d.dart", "import 'e.dart';\nint d = e;\n");
        let missing = oracle();
        assert!(
            codes(&missing)
                .iter()
                .any(|code| code == "uri_does_not_exist"),
            "{:?}",
            codes(&missing)
        );
        assert_eq!(
            ask().expect("an importer of a missing file answers"),
            missing
        );
        write("lib/e.dart", "int e = 0;\n");
        let answer = ask().expect("the imported file's arrival answers");
        let found = oracle();
        assert_ne!(found, missing);
        assert_eq!(answer, found);

        remove("lib/c.dart");
        let answer = ask().expect("a vanished file answers");
        assert_eq!(answer, oracle());
        remove("lib/e.dart");
        let gone = oracle();
        assert!(codes(&gone).iter().any(|code| code == "uri_does_not_exist"));
        // The server's own watcher has taken the removal in first.
        std::thread::sleep(Duration::from_secs(1));
        assert_eq!(ask().expect("a vanished import answers"), gone);

        write("lib/e.dart", "int e = 'z';\n");
        std::thread::sleep(Duration::from_secs(1));
        let back = oracle();
        assert_ne!(back, gone);
        assert_eq!(ask().expect("a file the watcher added first answers"), back);

        write("lib/f.dart", "int f = 'y';\n");
        let expected = oracle();
        assert_eq!(
            held("lib/f.dart").expect("a new file the IDE holds answers"),
            expected
        );
        assert_eq!(
            ask().expect("the new file the IDE let go answers"),
            expected
        );

        // Build output's YAML and manifests are read by no one.
        std::fs::create_dir_all(root.join("build/app/intermediates")).expect("dir");
        write(
            "build/app/intermediates/AndroidManifest.xml",
            "<manifest xmlns:android=\"http://schemas.android.com/apk/res/android\"/>\n",
        );
        write("build/app/outputs.yaml", "built: true\n");
        let answer = ask().expect("build output answers");
        assert_eq!(answer, oracle());

        write(
            "pubspec.yaml",
            "name: fx\nenvironment:\n  sdk: ^3.8.0\n# changed\n",
        );
        let refused = ask().expect_err("a changed input refuses");
        assert!(
            refused.contains(crate::ide::proxy::INPUTS_CHANGED),
            "{refused}"
        );
    }

    /// The breaks of path identity [`path_identity_refuses`] walks, one
    /// per session: each sticks its session to refusal.
    pub(in crate::ide) const PATH_BREAKS: [&str; 4] =
        ["case", "linked file", "linked folder", "inert links"];

    /// One break of path identity (`paths`, of [`PATH_BREAKS`]) over a
    /// session that answers: the session refuses from then on, and
    /// `oracle` — the answer the run falls back to — holds the files
    /// `dart analyze` sees through it.
    pub(in crate::ide) fn path_identity_refuses(
        root: &Path,
        paths: &str,
        ask: impl Fn() -> Result<Report, String>,
        oracle: impl Fn() -> Report,
    ) {
        let outside = root.parent().expect("a parent").join("outside");
        std::fs::create_dir_all(&outside).expect("outside");
        std::fs::write(outside.join("o.dart"), "int o = 'out';\n").expect("write");
        let files = |report: &Report| -> Vec<String> {
            let mut files: Vec<String> = report
                .rows
                .iter()
                .map(|row| row.location.file.to_string())
                .collect();
            files.dedup();
            files
        };
        let at = |path: &str| root.join(path).display().to_string();
        let expect = match paths {
            "case" => {
                std::fs::write(root.join("lib/kase.dart"), "int kase = 'k';\n").expect("write");
                let expected = oracle();
                assert_eq!(ask().expect("a new file answers"), expected);
                if std::fs::metadata(root.join("lib/KASE.dart")).is_err() {
                    // A case-sensitive file system: two names differing by
                    // case are two files to the walk, the server and `dart
                    // analyze` alike — nothing breaks.
                    std::fs::write(root.join("lib/Kase.dart"), "int kase2 = 'K';\n")
                        .expect("write");
                    let expected = oracle();
                    assert!(files(&expected).contains(&at("lib/Kase.dart")));
                    assert_eq!(ask().expect("two names, two files"), expected);
                    eprintln!("case-sensitive file system: two names differing by case answer");
                    return;
                }
                std::fs::rename(root.join("lib/kase.dart"), root.join("lib/Kase.dart"))
                    .expect("rename");
                at("lib/Kase.dart")
            }
            "linked file" => {
                std::os::unix::fs::symlink(outside.join("o.dart"), root.join("lib/olink.dart"))
                    .expect("link");
                at("lib/olink.dart")
            }
            "linked folder" => {
                std::os::unix::fs::symlink(&outside, root.join("lib/odir")).expect("link");
                at("lib/odir/o.dart")
            }
            "inert links" => {
                // Links into trees of neither Dart files nor inputs — a
                // macOS framework's, a pnpm `node_modules`', one that
                // dangles — answer; a Dart file below one breaks.
                let framework = root.join("build/macos/Build/X.framework");
                std::fs::create_dir_all(framework.join("Versions/A/Headers")).expect("dir");
                std::fs::write(framework.join("Versions/A/Headers/x.h"), "").expect("h");
                std::os::unix::fs::symlink("A", framework.join("Versions/Current")).expect("link");
                std::os::unix::fs::symlink("Versions/Current/Headers", framework.join("Headers"))
                    .expect("link");
                let store = root.join("node_modules/.pnpm/left-pad@1/node_modules/left-pad");
                std::fs::create_dir_all(&store).expect("dir");
                std::fs::write(store.join("package.json"), "{}").expect("write");
                std::fs::write(store.join("action.yml"), "runs: {}\n").expect("write");
                std::os::unix::fs::symlink(&store, root.join("node_modules/left-pad"))
                    .expect("link");
                std::os::unix::fs::symlink(root.join("gone"), root.join("lib/dangling"))
                    .expect("link");
                let expected = oracle();
                assert_eq!(ask().expect("inert links answer"), expected);
                std::fs::write(root.join("lib/inert.dart"), "int inert = 'i';\n").expect("write");
                let expected = oracle();
                assert_eq!(ask().expect("a move beside inert links answers"), expected);
                std::fs::write(store.join("pad.dart"), "int pad = 'p';\n").expect("write");
                at("node_modules/left-pad/pad.dart")
            }
            other => panic!("no break {other}"),
        };
        let refused = ask().expect_err("a break of path identity refuses");
        assert!(
            refused.contains(crate::ide::proxy::PATHS_DIFFER),
            "{paths}: {refused}"
        );
        let fallback = files(&oracle());
        assert!(fallback.contains(&expect), "{paths}: {fallback:?}");
        assert!(
            !fallback.contains(&at("lib/kase.dart")),
            "{paths}: {fallback:?}"
        );
        // Undone, the session still refuses: the server's view is not
        // proven to have followed.
        match paths {
            "case" => std::fs::rename(root.join("lib/Kase.dart"), root.join("lib/kase.dart"))
                .expect("rename back"),
            "linked file" => std::fs::remove_file(root.join("lib/olink.dart")).expect("unlink"),
            "inert links" => {
                std::fs::remove_file(root.join("node_modules/left-pad/pad.dart")).expect("rm")
            }
            _ => std::fs::remove_file(root.join("lib/odir")).expect("unlink"),
        }
        let refused = ask().expect_err("the session stays refused");
        assert!(
            refused.contains(crate::ide::proxy::PATHS_DIFFER),
            "{refused}"
        );
    }

    /// The workspaces [`baseline_case`] walks, each set up before its
    /// session starts ([`prepare`]).
    pub(in crate::ide) const BASELINE_CASES: [&str; 6] = [
        "linked include",
        "outside linked include",
        "asset",
        "dangling link",
        "file link",
        "hard link",
    ];

    /// Sets `root` up for one of [`BASELINE_CASES`].
    pub(in crate::ide) fn prepare(root: &Path, case: &str) {
        let base = root.parent().expect("a parent");
        let write = |path: &Path, text: &str| {
            std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
            std::fs::write(path, text).expect("write");
        };
        let include = || {
            let options =
                std::fs::read_to_string(root.join("analysis_options.yaml")).expect("read");
            write(
                &root.join("analysis_options.yaml"),
                &format!("include: shared/lints.yaml\n{options}"),
            );
        };
        match case {
            "linked include" => {
                write(
                    &root.join("cfg_real/lints.yaml"),
                    "linter:\n  rules:\n    - avoid_print\n",
                );
                std::os::unix::fs::symlink("cfg_real", root.join("shared")).expect("link");
                include();
            }
            "outside linked include" => {
                write(
                    &base.join("outside_cfg/lints.yaml"),
                    "linter:\n  rules:\n    - avoid_print\n",
                );
                std::os::unix::fs::symlink(base.join("outside_cfg"), root.join("shared"))
                    .expect("link");
                include();
            }
            "asset" => {
                write(
                    &root.join("pubspec.yaml"),
                    "name: fx\nenvironment:\n  sdk: ^3.8.0\nflutter:\n  assets:\n    - assets/a.png\n",
                );
                write(&root.join("assets/a.png"), "png");
            }
            "dangling link" => {
                std::os::unix::fs::symlink(base.join("later"), root.join("lib/later"))
                    .expect("link");
            }
            "file link" => {
                write(&base.join("outside2/o.dart"), "int o = 1;\n");
                std::os::unix::fs::symlink(
                    base.join("outside2/o.dart"),
                    root.join("lib/olink.dart"),
                )
                .expect("link");
            }
            "hard link" => {
                write(&root.join("lib/h.dart"), "int h = 1;\n");
                std::fs::create_dir_all(base.join("outside3")).expect("dir");
                std::fs::hard_link(root.join("lib/h.dart"), base.join("outside3/h.dart"))
                    .expect("hard link");
            }
            other => panic!("no case {other}"),
        }
    }

    /// One of [`BASELINE_CASES`] over a session started on the prepared
    /// workspace: an options include reached through a link refuses from
    /// the start; an asset that vanishes, or a dangling link whose target
    /// appears with a Dart file, refuses once it happens; an edit of a
    /// linked file's target, or of a hard-linked file through its name
    /// outside the workspace, answers. Every fallback — `oracle` — sees the
    /// change.
    pub(in crate::ide) fn baseline_case(
        root: &Path,
        case: &str,
        ask: impl Fn() -> Result<Report, String>,
        oracle: impl Fn() -> Report,
    ) {
        let base = root.parent().expect("a parent");
        let codes = |report: &Report| -> Vec<(String, String)> {
            report
                .rows
                .iter()
                .map(|row| (row.location.file.to_string(), row.code.clone()))
                .collect()
        };
        let first = first_answer(&ask);
        let lints = "linter:\n  rules:\n    - avoid_print\n    - prefer_double_quotes\n";
        let refused = |reason: &str| {
            let refused = ask().expect_err("refused");
            assert!(refused.contains(reason), "{case}: {refused}");
        };
        match case {
            "linked include" | "outside linked include" => {
                let reason = first.expect_err("a linked include refuses from the start");
                assert!(
                    reason.contains(crate::ide::proxy::PATHS_DIFFER),
                    "{case}: {reason}"
                );
                let target = if case == "linked include" {
                    root.join("cfg_real/lints.yaml")
                } else {
                    base.join("outside_cfg/lints.yaml")
                };
                std::fs::write(target, lints).expect("edit");
                assert!(
                    codes(&oracle())
                        .iter()
                        .any(|(_, code)| code == "prefer_double_quotes"),
                    "{case}: the fallback reads the edited include"
                );
                refused(crate::ide::proxy::PATHS_DIFFER);
            }
            "asset" => {
                assert_eq!(first.expect("answers"), oracle());
                std::fs::write(root.join("assets/a.png"), "a new png").expect("rewrite");
                assert_eq!(ask().expect("a write moves no read"), oracle());
                std::fs::remove_file(root.join("assets/a.png")).expect("rm");
                assert!(codes(&oracle()).contains(&(
                    root.join("pubspec.yaml").display().to_string(),
                    "asset_does_not_exist".to_owned()
                )));
                refused(crate::ide::proxy::INPUTS_CHANGED);
            }
            "dangling link" => {
                assert_eq!(first.expect("a dangling link answers"), oracle());
                std::fs::create_dir_all(base.join("later")).expect("target");
                std::fs::write(base.join("later/x.dart"), "int later = 'bad';\n").expect("x");
                let later = root.join("lib/later/x.dart").display().to_string();
                assert!(codes(&oracle()).iter().any(|(file, _)| *file == later));
                refused(crate::ide::proxy::PATHS_DIFFER);
            }
            "file link" => {
                assert_eq!(first.expect("a file link answers"), oracle());
                std::fs::write(base.join("outside2/o.dart"), "int o = 'bad';\n").expect("edit");
                let expected = oracle();
                let linked = root.join("lib/olink.dart").display().to_string();
                assert!(codes(&expected).iter().any(|(file, _)| *file == linked));
                assert_eq!(ask().expect("an edited link target answers"), expected);
            }
            "hard link" => {
                assert_eq!(first.expect("a hard-linked file answers"), oracle());
                std::fs::write(base.join("outside3/h.dart"), "int h = 'bad';\n")
                    .expect("write in place");
                let expected = oracle();
                let linked = root.join("lib/h.dart").display().to_string();
                assert!(codes(&expected).iter().any(|(file, _)| *file == linked));
                assert_eq!(
                    ask().expect("a hard link written elsewhere answers"),
                    expected
                );
            }
            other => panic!("no case {other}"),
        }
    }

    /// The fake JetBrains client: one JSON line per message, string ids,
    /// every line it reads kept.
    struct JetBrains {
        to: UnixStream,
        inbox: std::sync::mpsc::Receiver<Value>,
        seen: Vec<Value>,
        sent: u64,
    }

    impl JetBrains {
        fn start(to: UnixStream, from: UnixStream) -> Self {
            let (send, inbox) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let mut reader = BufReader::new(from);
                while let Ok(Frame::Message(line)) = read(&mut reader) {
                    // The plugin ignores lines that are no JSON object.
                    if !line.starts_with(b"{") {
                        continue;
                    }
                    let message: Value = serde_json::from_slice(&line).expect("JSON");
                    if send.send(message).is_err() {
                        return;
                    }
                }
            });
            Self {
                to,
                inbox,
                seen: Vec::new(),
                sent: 0,
            }
        }

        fn send(&mut self, method: &str, params: Value) -> String {
            self.sent += 1;
            let id = self.sent.to_string();
            let mut line = json!({"id": id, "method": method, "params": params}).to_string();
            line.push('\n');
            self.to.write_all(line.as_bytes()).expect("send");
            id
        }

        fn request(&mut self, method: &str, params: Value) -> Value {
            let id = self.send(method, params);
            loop {
                let message = self
                    .inbox
                    .recv_timeout(Duration::from_secs(60))
                    .expect("an answer");
                self.seen.push(message.clone());
                if message["id"] == id.as_str() {
                    return message;
                }
            }
        }

        fn drain(&mut self) {
            while let Ok(message) = self.inbox.try_recv() {
                self.seen.push(message);
            }
        }
    }

    /// A proxied server over `root` with a fake JetBrains in front, past
    /// its opening sequence (version, status, capabilities with URIs,
    /// roots with `.idea` excluded, priority files, subscriptions).
    fn jetbrains(dart: &Path, root: &Path) -> (JetBrains, std::thread::JoinHandle<u8>) {
        let (proxy_in, ide_out) = UnixStream::pair().expect("pair");
        let (ide_in, proxy_out) = UnixStream::pair().expect("pair");
        let args: Vec<String> = [
            "language-server",
            "--client-id=IntelliJ-IDEA",
            "--client-version=2025.1",
            "--protocol=analyzer",
            "--suppress-analytics",
        ]
        .map(String::from)
        .into();
        let proxy = {
            let dart = dart.to_path_buf();
            std::thread::spawn(move || run_with::<Legacy>(&dart, &args, proxy_in, proxy_out))
        };
        let mut ide = JetBrains::start(ide_out, ide_in);
        let version = ide.request("server.getVersion", json!({}));
        let version = version["result"]["version"].as_str().expect("a version");
        assert!(version.starts_with("1."), "{version}");
        ide.request(
            "server.setSubscriptions",
            json!({"subscriptions": ["STATUS"]}),
        );
        ide.request(
            "server.setClientCapabilities",
            json!({"requests": ["openUrlRequest", "showMessageRequest"], "supportsUris": true}),
        );
        let uri = |path: &str| file_uri(&root.join(path));
        ide.request(
            "analysis.setAnalysisRoots",
            json!({"included": [file_uri(root)], "excluded": [uri(".idea"), uri(".dart_tool")]}),
        );
        ide.request(
            "analysis.setPriorityFiles",
            json!({"files": [uri("lib/a.dart")]}),
        );
        ide.request(
            "analysis.setSubscriptions",
            json!({"subscriptions": {"NAVIGATION": [uri("lib/a.dart")],
                "HIGHLIGHTS": [uri("lib/a.dart")], "OUTLINE": [uri("lib/a.dart")]}}),
        );
        (ide, proxy)
    }

    /// Each break of path identity — a case-only rename, a linked file, a
    /// linked folder — refuses its session for good, and the answer the
    /// run falls back to holds the files `dart analyze` sees.
    #[test]
    #[ignore = "drives a Dart 3.12 or 3.13 analysis server; run with XDG_CACHE_HOME set to a scratch dir"]
    fn live_path_identity_breaks_refuse() {
        for paths in PATH_BREAKS {
            let Some((dart, sdk, root)) = live_fixture() else {
                return;
            };
            let aims = [Aim::Dir(root.clone())];
            let (mut ide, proxy) = jetbrains(&dart, &root);
            let ask = || super::super::ask(&root, &aims, &sdk);
            first_answer(ask).expect("the first idle answers");
            path_identity_refuses(&root, paths, ask, || oracle(&sdk, &root, &aims));
            ide.request("server.shutdown", json!({}));
            assert_eq!(proxy.join().expect("the proxy"), 0);
        }
    }

    /// Each of [`BASELINE_CASES`] over its own session.
    #[test]
    #[ignore = "drives a Dart 3.12 or 3.13 analysis server; run with XDG_CACHE_HOME set to a scratch dir"]
    fn live_baseline_inputs() {
        for case in BASELINE_CASES {
            let Some((dart, sdk, root)) = live_fixture() else {
                return;
            };
            prepare(&root, case);
            let aims = [Aim::Dir(root.clone())];
            let (mut ide, proxy) = jetbrains(&dart, &root);
            let ask = || super::super::ask(&root, &aims, &sdk);
            baseline_case(&root, case, ask, || oracle(&sdk, &root, &aims));
            ide.request("server.shutdown", json!({}));
            assert_eq!(proxy.join().expect("the proxy"), 0);
        }
    }

    /// The live round trip: a Dart 3.12 or 3.13 server behind the proxy, a fake
    /// JetBrains in front (its own message sequence: version, status,
    /// capabilities with URIs, roots with `.idea` excluded, priority files,
    /// subscriptions, whole-file overlays, shutdown), every answer checked
    /// against the resident path's report over the same tree.
    #[test]
    #[ignore = "drives a Dart 3.12 or 3.13 analysis server; run with XDG_CACHE_HOME set to a scratch dir"]
    fn live_answers_match_the_resident_server() {
        let Some((dart, sdk, root)) = live_fixture() else {
            return;
        };
        let aims = [Aim::Dir(root.clone())];
        let ask = || {
            let started = Instant::now();
            let answer = super::super::ask(&root, &aims, &sdk);
            eprintln!(
                "ask: {:?} ok={} settles={:?}",
                started.elapsed(),
                answer.is_ok(),
                SETTLES.lock().last()
            );
            answer
        };
        let write_file = |path: &str, text: &str| {
            std::fs::write(root.join(path), text).expect("write");
        };

        let (mut ide, proxy) = jetbrains(&dart, &root);
        let uri = |path: &str| file_uri(&root.join(path));

        let expected = oracle(&sdk, &root, &aims);
        assert!(!expected.rows.is_empty());
        assert_eq!(first_answer(ask).expect("the first idle answers"), expected);
        // Nothing changed: the anchor pin alone, answered again.
        assert_eq!(ask().expect("a quiet workspace answers"), expected);

        // A disk edit the IDE never saw: pinned, settled, answered.
        write_file(
            "lib/b.dart",
            "int bValue() => 1;\nclass B {}\nint broken = 's';\n",
        );
        let expected = oracle(&sdk, &root, &aims);
        assert_eq!(ask().expect("an edit on disk answers"), expected);

        // A clean overlay answers; an edit to it refuses; a revert answers.
        let a = uri("lib/a.dart");
        let text = std::fs::read_to_string(root.join("lib/a.dart")).expect("a.dart");
        ide.request(
            "analysis.updateContent",
            json!({"files": {&a: {"type": "add", "content": text}}}),
        );
        assert_eq!(ask().expect("a clean overlay answers"), expected);
        ide.request(
            "analysis.updateContent",
            json!({"files": {&a: {"type": "change", "edits":
                [{"offset": 0, "length": 0, "replacement": "// dirty\n"}]}}}),
        );
        let dirty = ask().expect_err("a dirty overlay refuses");
        assert!(dirty.contains("unsaved"), "{dirty}");
        ide.request(
            "analysis.updateContent",
            json!({"files": {&a: {"type": "change", "edits":
                [{"offset": 0, "length": 9, "replacement": ""}]}}}),
        );
        assert_eq!(ask().expect("a reverted overlay answers"), expected);
        ide.request(
            "analysis.updateContent",
            json!({"files": {&a: {"type": "remove"}}}),
        );
        assert_eq!(ask().expect("a saved file answers"), expected);

        // Files that appear or vanish: pinned, added to (or re-read by)
        // their context, answered; a non-Dart input sticks to refusal.
        let mut open = |path: &str, text: Option<String>| {
            let change = match text {
                Some(text) => json!({"type": "add", "content": text}),
                None => json!({"type": "remove"}),
            };
            ide.request(
                "analysis.updateContent",
                json!({"files": {uri(path): change}}),
            );
        };
        moved_files_answer(
            &root,
            ask,
            || oracle(&sdk, &root, &aims),
            |path| {
                open(
                    path,
                    Some(std::fs::read_to_string(root.join(path)).expect("read")),
                );
                let answer = ask();
                open(path, None);
                answer
            },
        );

        let shutdown = Instant::now();
        ide.request("server.shutdown", json!({}));
        assert_eq!(proxy.join().expect("the proxy"), 0);
        assert!(
            shutdown.elapsed() < Duration::from_secs(5),
            "{:?}",
            shutdown.elapsed()
        );
        let _ = ide.to.shutdown(std::net::Shutdown::Write);
        ide.drain();
        for message in &ide.seen {
            assert!(
                !message["id"]
                    .as_str()
                    .is_some_and(|id| id.starts_with(ID_PREFIX)),
                "an injected response reached the IDE: {message}"
            );
            assert_ne!(message["event"], "server.error", "{message}");
        }
        assert!(
            !crate::ide::endpoint_path(&root).exists(),
            "the endpoint is gone with the session"
        );
    }
}
