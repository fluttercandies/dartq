//! The LSP side of the proxy (VS Code / Dart-Code): the base protocol's
//! framing, what the IDE's and the server's messages tell, and the pin.
//!
//! Framing is minimal: `Content-Length` headers, a blank line, the body.
//! Bodies are forwarded as the bytes that came in; only the header block
//! is re-spelled (a `Content-Type` header, which no Dart client or server
//! sends or reads, is dropped).

use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use parking_lot::Mutex;
use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};
use serde_json::{Value, json};

use super::lsp_plugins::{self, Caps, Docs};
use super::offload::Offload;
use super::proxy::{
    self, ATTEMPTS, CYCLE_GRACE, Doc, Effect, ID_PREFIX, Pin, SETTLE, Session, State, Wire, id_key,
};
use super::rows::path_of_uri;
use super::text;
use crate::Aim;
use crate::covered;
use crate::report::Row;
use crate::support::Version;

/// The largest body a frame may announce: far past any real message,
/// small enough that a corrupt header cannot drive the allocation.
const MAX_BODY: usize = 1 << 30;

/// One read off a stream.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Frame {
    Message(Vec<u8>),
    /// The stream ended between frames.
    Eof,
    /// The bytes are no frame: what was consumed, verbatim, for the
    /// caller's raw pass-through of the rest.
    Garbage(Vec<u8>),
}

pub(crate) fn read(reader: &mut impl BufRead) -> io::Result<Frame> {
    let mut raw = Vec::new();
    let mut length = None;
    loop {
        let start = raw.len();
        if reader.read_until(b'\n', &mut raw)? == 0 {
            return Ok(if raw.is_empty() {
                Frame::Eof
            } else {
                Frame::Garbage(raw)
            });
        }
        let line = &raw[start..];
        let Some(line) = line.strip_suffix(b"\r\n") else {
            return Ok(Frame::Garbage(raw));
        };
        if line.is_empty() {
            break;
        }
        let Ok(line) = std::str::from_utf8(line) else {
            return Ok(Frame::Garbage(raw));
        };
        let Some((name, value)) = line.split_once(':') else {
            return Ok(Frame::Garbage(raw));
        };
        if name.trim().eq_ignore_ascii_case("content-length") {
            match value.trim().parse::<usize>() {
                Ok(n) if n <= MAX_BODY => length = Some(n),
                _ => return Ok(Frame::Garbage(raw)),
            }
        }
    }
    let Some(length) = length else {
        return Ok(Frame::Garbage(raw));
    };
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    Ok(Frame::Message(body))
}

/// Writes one frame; the caller flushes.
pub(crate) fn write(writer: &mut impl Write, body: &[u8]) -> io::Result<()> {
    write!(writer, "Content-Length: {}\r\n\r\n", body.len())?;
    writer.write_all(body)
}

/// Arguments that change nothing the server analyzes. `--lsp` is the
/// IDE's spelling of the protocol and is replaced by `--protocol=lsp`.
const ALLOWED_PREFIXES: [&str; 3] = ["--client-id=", "--client-version=", "--start-reason="];
const ALLOWED: [&str; 2] = ["--protocol=lsp", "--lsp"];
/// The progress token of the server's analysis status.
const TOKEN: &str = "ANALYZING";

/// The IDE messages the proxy observes.
const IDE_METHODS: [&str; 7] = [
    "initialize",
    "initialized",
    "workspace/didChangeWorkspaceFolders",
    "textDocument/didOpen",
    "textDocument/didChange",
    "textDocument/didClose",
    "textDocument/codeAction",
];
/// The server messages the proxy observes always; the outline family
/// only while it holds documents of its own.
const SERVER_METHODS: [&str; 5] = [
    "window/workDoneProgress/create",
    "workspace/configuration",
    "$/progress",
    "window/showMessage",
    "textDocument/publishDiagnostics",
];
const OUTLINES: [&str; 3] = [
    "dart/textDocument/publishOutline",
    "dart/textDocument/publishFlutterOutline",
    "dart/textDocument/publishClosingLabels",
];

/// The progress counters as of one echo response.
#[derive(Clone, Copy, Debug)]
pub(super) struct Mark {
    started: u64,
    ended: u64,
}

/// What the LSP traffic has told.
#[derive(Default)]
pub(super) struct Lsp {
    folders: Vec<PathBuf>,
    related: bool,
    code_description: bool,
    only_open: bool,
    initialized: bool,
    config_ids: HashSet<String>,
    config_seen: bool,
    /// The global `analysisExcludedFolders` the server first took.
    excluded: Option<Vec<String>>,
    progress_ids: HashSet<String>,
    /// Files the proxy itself opened.
    synthetic: HashSet<PathBuf>,
    diagnostics: HashMap<String, Vec<Value>>,
    /// `ANALYZING` cycles created and ended.
    started: u64,
    ended: u64,
    /// Responses to the proxy's echoes: the counters at their place in
    /// the stream, or the server's error.
    echoes: HashMap<String, Result<Mark, String>>,
    /// What the conversions of plugin results read off the IDE.
    caps: Caps,
    /// The IDE answers `workspace/configuration`: the server sets its
    /// roots only after that answer, so an overlay sent right after
    /// `initialized` precedes them.
    configures: bool,
    /// Each open document's version, as the server keeps it
    /// (`documentVersions`): the edits of a code action name it.
    versions: HashMap<String, Value>,
    /// The version the proxy's own options overlay last carried, while
    /// the server holds it open.
    options_version: Option<i64>,
    /// Files whose diagnostics the IDE now shows non-empty
    /// (`_filesWithClientDiagnostics`).
    shown: HashSet<String>,
    /// Code actions the sidecar answers too, by request id.
    asks: HashMap<String, lsp_plugins::Ask>,
}

impl Lsp {
    fn quiet(&self) -> bool {
        self.started == self.ended
    }

    fn mark(&self) -> Mark {
        Mark {
            started: self.started,
            ended: self.ended,
        }
    }
}

/// The language server's command line from the IDE's arguments, and the
/// arguments outside the whitelist.
fn server_args(args: &[String]) -> (Vec<String>, Vec<String>) {
    let args = match args.split_first() {
        Some((first, rest)) if first == "language-server" => rest,
        _ => args,
    };
    let odd = args
        .iter()
        .filter(|arg| {
            !ALLOWED.contains(&arg.as_str())
                && !ALLOWED_PREFIXES
                    .iter()
                    .any(|prefix| arg.starts_with(prefix))
        })
        .cloned()
        .collect();
    let mut argv: Vec<String> = vec!["language-server".into()];
    argv.extend(args.iter().filter(|arg| *arg != "--lsp").cloned());
    if !argv
        .iter()
        .any(|arg| arg == "--protocol" || arg.starts_with("--protocol="))
    {
        argv.push("--protocol=lsp".into());
    }
    (argv, odd)
}

impl Wire for Lsp {
    const NAME: &'static str = "LSP";
    /// Read against 3.12.2 and 3.13.7 (`pkg/analysis_server`), which
    /// agree on every fact the pin, the rows and the offload stand on:
    /// `handler_text_document_changes.dart` (open and close handled
    /// synchronously, close an unconditional `changeFile`),
    /// `handler_experimental_echo.dart`, `handler_initialized.dart`,
    /// `LspAnalysisServer` (`sendStatusNotification` and the progress
    /// cycle, `_afterOverlayChanged`; 3.13 only drops the extra
    /// `notifyDeclarationsTracker` → `scheduler.notify()` beside the
    /// `changeFile`, which notifies itself, and hands its plugins
    /// `setAnalysisRoots` from `_refreshAnalysisRoots`), `source_edits.dart`
    /// (`applyAndConvertEditsToServer`), `mapping.dart` (`toDiagnostic`,
    /// `pluginToDiagnostic`: 3.13 only wraps the message as `Either2`,
    /// the same JSON string), the code-action computer and producers.
    /// The two differences sit in `lsp_plugins` ([`Caps::of`]).
    ///
    /// 3.11.6 holds the same facts for the pinned view and the rows
    /// (`tools/ide-upstream`: the edit application and the hidden and
    /// excluded folders are the same source or the same rule); its plugin
    /// offload stays off, the sidecar verifying no 3.11 pair.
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
        // A response to a server request the proxy watches has no method
        // to find: while one is pending, everything is read.
        let pending = {
            let state = state.lock();
            !state.wire.config_ids.is_empty() || !state.wire.progress_ids.is_empty()
        };
        if !pending && !proxy::wanted(body, &IDE_METHODS) {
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
        let outlines = !state.lock().wire.synthetic.is_empty();
        if !proxy::wanted(body, &SERVER_METHODS) && !(outlines && proxy::wanted(body, &OUTLINES)) {
            return true;
        }
        let message: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
        let mut state = state.lock();
        if message.is_null() {
            state.refuse("the server sent a message that is not JSON");
            return true;
        }
        observe_server(&mut state, &message)
    }

    fn refusals(&self, reasons: &mut Vec<String>) {
        if self.only_open {
            reasons.push("onlyAnalyzeProjectsWithOpenFiles is on".into());
        }
        if !(self.related && self.code_description) {
            reasons
                .push("the IDE declares no relatedInformation or codeDescription support".into());
        }
        if !self.config_seen {
            reasons.push("the IDE's configuration was never seen".into());
        }
    }

    fn reported(&self) -> Vec<PathBuf> {
        self.diagnostics
            .keys()
            .filter_map(|uri| path_of_uri(uri))
            .collect()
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
                .ok_or("the language server's stdin is closed")?;
            let echo = json!({"jsonrpc": "2.0", "id": id, "method": "experimental/echo",
                "params": {"dartq": id}});
            write(stdin, echo.to_string().as_bytes())
                .map_err(|error| format!("the language server took no echo: {error}"))?;
        }
        let mut state = session.wait(Instant::now() + SETTLE, |state| {
            state.wire.echoes.contains_key(&id)
        })?;
        state.wire.echoes.remove(&id).expect("waited for").map(drop)
    }

    fn offload_refusal(&self) -> Option<String> {
        if !self.configures {
            return Some("the IDE answers no workspace/configuration".into());
        }
        self.only_open
            .then(|| "onlyAnalyzeProjectsWithOpenFiles is on".into())
    }

    const OVERLAY_AFTER: bool = true;

    fn set_options(state: &mut State<Self>, path: &Path, text: &str) -> Vec<u8> {
        let uri = proxy::file_uri(path);
        let message = match state.wire.options_version {
            None => {
                state.wire.options_version = Some(0);
                json!({"jsonrpc": "2.0", "method": "textDocument/didOpen",
                    "params": {"textDocument": {"uri": uri, "languageId": "yaml",
                        "version": 0, "text": text}}})
            }
            Some(version) => {
                state.wire.options_version = Some(version + 1);
                json!({"jsonrpc": "2.0", "method": "textDocument/didChange",
                    "params": {"textDocument": {"uri": uri, "version": version + 1},
                        "contentChanges": [{"text": text}]}})
            }
        };
        message.to_string().into_bytes()
    }

    fn withdraw(state: &mut State<Self>, path: &Path, id: &str) -> Vec<Vec<u8>> {
        let uri = proxy::file_uri(path);
        let held = state
            .docs
            .values()
            .find(|doc| doc.path.as_deref() == Some(path))
            .and_then(|doc| String::from_utf16(&doc.text).ok());
        let mut frames = Vec::new();
        if let Some(text) = held {
            let version = state
                .wire
                .versions
                .get(&uri)
                .cloned()
                .unwrap_or(Value::Null);
            frames.push(json!({"jsonrpc": "2.0", "method": "textDocument/didChange",
                "params": {"textDocument": {"uri": uri, "version": version},
                    "contentChanges": [{"text": text}]}}));
        } else if state.wire.options_version.take().is_some() {
            frames.push(json!({"jsonrpc": "2.0", "method": "textDocument/didClose",
                "params": {"textDocument": {"uri": uri}}}));
        }
        let mut frames: Vec<Vec<u8>> = frames
            .into_iter()
            .map(|frame| frame.to_string().into_bytes())
            .collect();
        frames.push(Self::reanalyze(id));
        frames
    }

    fn reanalyze(id: &str) -> Vec<u8> {
        json!({"jsonrpc": "2.0", "id": id, "method": "dart/reanalyze"})
            .to_string()
            .into_bytes()
    }

    fn publish(state: &mut State<Self>, path: &Path) -> Option<Vec<u8>> {
        publish(state, path)
    }

    fn merge(
        state: &Mutex<State<Self>>,
        id: &str,
        response: &[u8],
        results: Vec<Option<Value>>,
    ) -> Option<Vec<u8>> {
        let mut state = state.lock();
        let ask = state.wire.asks.remove(id)?;
        let mut message: Value = serde_json::from_slice(response).ok()?;
        // The server holds the proxy's options overlay open; the stock
        // server would know no version of a document the IDE does not
        // hold (`getVersionedDocumentIdentifier`).
        if state.wire.options_version.is_some()
            && let Some(offload) = &state.offload
        {
            unversion(
                &mut message["result"],
                &proxy::file_uri(&offload.admitted.plan.options),
            );
        }
        let list = message["result"].as_array()?;
        let mut results = results.into_iter();
        let fixes = if ask.any_of("quickfix") {
            results.next().flatten()
        } else {
            None
        };
        let assists = if ask.any_of("refactor") {
            results.next().flatten()
        } else {
            None
        };
        let state = &*state;
        let version = |path: &Path| {
            let uri = proxy::file_uri(path);
            let version = state
                .wire
                .versions
                .get(&uri)
                .cloned()
                .unwrap_or(Value::Null);
            json!({"uri": uri, "version": version})
        };
        let mut lines = |path: &Path| proxy::lines_of(state, path);
        let mut docs = Docs {
            version: &version,
            lines: &mut lines,
        };
        let merged = lsp_plugins::merge(
            list,
            fixes.as_ref(),
            assists.as_ref(),
            &ask,
            &state.wire.caps,
            &mut docs,
        )?;
        let answer = json!({"jsonrpc": "2.0", "id": message["id"], "result": merged});
        Some(answer.to_string().into_bytes())
    }

    fn collect(
        state: &Mutex<State<Self>>,
        version: &Version,
        aims: &[Aim],
        texts: &HashMap<PathBuf, Vec<u16>>,
    ) -> Result<Vec<(String, Vec<Row>)>, String> {
        let published: HashMap<String, Vec<Value>> = state
            .lock()
            .wire
            .diagnostics
            .iter()
            .filter(|(uri, _)| path_of_uri(uri).is_some_and(|path| covered(&path, aims)))
            .map(|(uri, list)| (uri.clone(), list.clone()))
            .collect();
        proxy::rebuild(&published, version, aims, texts)
    }
}

/// What the IDE's message tells: its folders and capabilities, its
/// documents, its configuration.
fn observe_ide(state: &mut State<Lsp>, message: &Value) -> Effect {
    let params = &message["params"];
    match message["method"].as_str() {
        Some("initialize") => {
            let folders = params["workspaceFolders"].as_array().map_or_else(
                || params["rootUri"].as_str().into_iter().collect::<Vec<_>>(),
                |folders| {
                    folders
                        .iter()
                        .filter_map(|folder| folder["uri"].as_str())
                        .collect()
                },
            );
            // One folder: the server's contexts over several (or nested)
            // roots are not the one root `dart analyze` and the resident
            // server analyze.
            if folders.len() > 1 {
                state.refuse(format!(
                    "the IDE opened {} workspace folders",
                    folders.len()
                ));
            }
            for uri in folders {
                match path_of_uri(uri) {
                    Some(path) => state.wire.folders.push(path),
                    None => state.refuse(format!("an unreadable workspace folder {uri}")),
                }
            }
            state.wire.caps = Caps::of(&params["capabilities"], state.line);
            state.wire.configures = params["capabilities"]["workspace"]["configuration"] == true;
            let diagnostics = &params["capabilities"]["textDocument"]["publishDiagnostics"];
            state.wire.related = diagnostics["relatedInformation"] == true;
            state.wire.code_description = diagnostics["codeDescriptionSupport"] == true;
            // Without it the server reports `$/analyzerStatus`, whose idle
            // cannot be told from one that predates a pin.
            if params["capabilities"]["window"]["workDoneProgress"] != true {
                state.refuse("the IDE takes no workDoneProgress");
            }
            state.wire.only_open =
                params["initializationOptions"]["onlyAnalyzeProjectsWithOpenFiles"] == true;
        }
        // The server reads no workspace file before `initialized` (it
        // sets its roots in that handler): the baseline goes first.
        Some("initialized") if !state.wire.initialized => {
            state.wire.initialized = true;
            return Effect::Baseline {
                roots: state.wire.folders.clone(),
                excluded: Vec::new(),
            };
        }
        Some("workspace/didChangeWorkspaceFolders") => {
            state.refuse("the IDE's workspace folders changed");
        }
        Some("textDocument/didOpen") => {
            let document = &params["textDocument"];
            state.edits += 1;
            if let (Some(uri), Some(text)) = (document["uri"].as_str(), document["text"].as_str()) {
                state.docs.insert(
                    uri.to_owned(),
                    Doc {
                        path: path_of_uri(uri),
                        text: text.encode_utf16().collect(),
                    },
                );
                state
                    .wire
                    .versions
                    .insert(uri.to_owned(), document["version"].clone());
                if state.wire.options_version.is_some()
                    && state.offload.as_ref().is_some_and(|offload| {
                        path_of_uri(uri).as_deref() == Some(offload.admitted.plan.options.as_path())
                    })
                {
                    // The IDE takes the options document over.
                    state.wire.options_version = None;
                }
                return moved_as(state, uri, Moved::Opened(document));
            }
            state.refuse("a didOpen without uri or text");
        }
        Some("textDocument/didChange") => {
            state.edits += 1;
            let uri = params["textDocument"]["uri"].as_str().unwrap_or_default();
            let changes = params["contentChanges"].as_array();
            let applied = match (state.docs.get_mut(uri), changes) {
                (Some(doc), Some(changes)) => text::apply(&mut doc.text, changes),
                (None, _) => Err("a change to a document that is not open".into()),
                (_, None) => Err("a change without content changes".into()),
            };
            if let Err(error) = applied {
                state.refuse(format!("an IDE edit could not be followed: {error}"));
                return Effect::Forward;
            }
            state
                .wire
                .versions
                .insert(uri.to_owned(), params["textDocument"]["version"].clone());
            return document_moved(state, uri, false);
        }
        Some("textDocument/didClose") => {
            state.edits += 1;
            if let Some(uri) = params["textDocument"]["uri"].as_str() {
                let effect = document_moved(state, uri, true);
                state.docs.remove(uri);
                state.wire.versions.remove(uri);
                return effect;
            }
        }
        Some("textDocument/codeAction") => return code_action(state, message),
        Some(_) => {}
        None => {
            let Some(id) = message.get("id") else {
                return Effect::Forward;
            };
            let id = id_key(id);
            if state.wire.config_ids.remove(&id) {
                state.wire.config_seen = true;
                return configuration(state, &message["result"]);
            } else if state.wire.progress_ids.remove(&id) && message.get("error").is_some() {
                state.refuse("the IDE refused the analysis progress token");
            }
        }
    }
    Effect::Forward
}

/// How one of the IDE's documents moved.
enum Moved<'a> {
    Opened(&'a Value),
    Changed,
    Closed,
}

/// An IDE document's move, for the plugin sidecar: its text as an
/// overlay (`_notifyPluginsOverlayChanged`), the open Dart documents as
/// the priority files (the server's priority set is its open documents),
/// and for the options file the server's copy rewritten with its plugins
/// blanked (the server must not start the plugins the sidecar runs) —
/// the IDE's own text otherwise as the IDE sent it.
fn document_moved(state: &mut State<Lsp>, uri: &str, closed: bool) -> Effect {
    moved_as(
        state,
        uri,
        if closed {
            Moved::Closed
        } else {
            Moved::Changed
        },
    )
}

fn moved_as(state: &mut State<Lsp>, uri: &str, moved: Moved<'_>) -> Effect {
    let Some(offload) = state.offload.clone() else {
        return Effect::Forward;
    };
    let Some(path) = path_of_uri(uri) else {
        return Effect::Forward;
    };
    let text = match moved {
        Moved::Closed => None,
        _ => state
            .docs
            .get(uri)
            .and_then(|doc| String::from_utf16(&doc.text).ok()),
    };
    offload.overlay(path.clone(), text.clone());
    if path.extension().is_some_and(|ext| ext == "dart") && !matches!(moved, Moved::Changed) {
        let open: Vec<PathBuf> = state
            .docs
            .iter()
            .filter(|(spelled, _)| !(matches!(moved, Moved::Closed) && *spelled == uri))
            .filter_map(|(_, doc)| doc.path.clone())
            .filter(|path| path.extension().is_some_and(|ext| ext == "dart"))
            .collect();
        offload.priority(open);
    }
    if path != offload.admitted.plan.options {
        return Effect::Forward;
    }
    let real = match &text {
        Some(text) => Some(text.clone()),
        None => proxy::read_stable(&path).and_then(|bytes| String::from_utf8(bytes).ok()),
    };
    let Some(blanked) = real.as_deref().and_then(super::offload::blanked) else {
        state.fallback = Some("the options file's plugins can no longer be blanked".into());
        return Effect::Forward;
    };
    let version = state.wire.versions.get(uri).cloned().unwrap_or(Value::Null);
    let frame = match moved {
        Moved::Opened(document) => {
            let mut document = document.clone();
            document["text"] = json!(blanked);
            json!({"jsonrpc": "2.0", "method": "textDocument/didOpen",
                "params": {"textDocument": document}})
        }
        Moved::Changed | Moved::Closed => {
            if matches!(moved, Moved::Closed) {
                // The server keeps the overlay, now the proxy's.
                state.wire.options_version = version.as_i64();
            }
            json!({"jsonrpc": "2.0", "method": "textDocument/didChange",
                "params": {"textDocument": {"uri": uri, "version": version},
                    "contentChanges": [{"text": blanked}]}})
        }
    };
    Effect::Rewrite(frame.to_string().into_bytes())
}

/// A `textDocument/codeAction` the sidecar answers too: the server's
/// offsets of its range (`CodeActionComputer.compute`: `toOffset` over
/// the document's lines), the kinds it wants, the requests for the host
/// (`getFixActions`, `getAssistActions` of `PluginCodeActionsProducer`,
/// each only when the request includes that kind of action).
fn code_action(state: &mut State<Lsp>, message: &Value) -> Effect {
    let Some(offload) = state.offload.clone().filter(|offload| offload.ready()) else {
        return Effect::Forward;
    };
    if !state.wire.caps.literals {
        return Effect::Forward;
    }
    let params = &message["params"];
    let Some(path) = params["textDocument"]["uri"].as_str().and_then(path_of_uri) else {
        return Effect::Forward;
    };
    // `server.isAnalyzed`: what the server does not analyze answers
    // nothing at all; a plugin answers for Dart files alone (`'*.dart'`).
    if !path.extension().is_some_and(|ext| ext == "dart") || !offload.reports(&path) {
        return Effect::Forward;
    }
    let Some(lines) = proxy::lines_of(state, &path) else {
        return Effect::Forward;
    };
    let at = |position: &Value| {
        let line = int(&position["line"])?;
        let character = int(&position["character"])?;
        Some((line, character, lines.offset(line, character)?))
    };
    let (Some((line, character, start)), Some((_, _, end))) =
        (at(&params["range"]["start"]), at(&params["range"]["end"]))
    else {
        return Effect::Forward;
    };
    let only = params["context"]["only"].as_array().map(|kinds| {
        kinds
            .iter()
            .filter_map(|kind| kind.as_str().map(str::to_owned))
            .collect()
    });
    let ask = lsp_plugins::Ask {
        path: path.clone(),
        start: (line, character),
        only,
        lines,
        offset: start,
        length: end.saturating_sub(start),
    };
    let requests = requests(&ask);
    if requests.is_empty() {
        return Effect::Forward;
    }
    let id = id_key(&message["id"]);
    state.wire.asks.insert(id.clone(), ask);
    state.held.insert(id.clone(), None);
    Effect::Ask { id, requests }
}

/// Every `textDocument` of `uri` under `value` with no version.
fn unversion(value: &mut Value, uri: &str) {
    match value {
        Value::Object(map) => {
            if let Some(document) = map.get_mut("textDocument")
                && document["uri"] == uri
                && document.get("version").is_some()
            {
                document["version"] = Value::Null;
            }
            map.values_mut().for_each(|value| unversion(value, uri));
        }
        Value::Array(list) => list.iter_mut().for_each(|value| unversion(value, uri)),
        _ => {}
    }
}

/// The host requests of one code action, fixes before assists.
fn requests(ask: &lsp_plugins::Ask) -> Vec<(&'static str, Value)> {
    let mut requests = Vec::new();
    if ask.any_of("quickfix") {
        requests.push((
            "edit.getFixes",
            Offload::fixes_params(&ask.path, ask.offset),
        ));
    }
    if ask.any_of("refactor") {
        requests.push((
            "edit.getAssists",
            Offload::assists_params(&ask.path, ask.offset, ask.length),
        ));
    }
    requests
}

fn int(value: &Value) -> Option<u32> {
    value.as_u64().and_then(|n| u32::try_from(n).ok())
}

/// The diagnostics the IDE gets for `path`: the server's then the
/// sidecar's, as `LspNotificationManager.sendAnalysisErrors` converts the
/// merged list (`pluginToDiagnostic`), sent unless both the list and what
/// the IDE shows are empty (`publishDiagnostics`). Plugin rows pass no
/// TODO filter: `_shouldSendError` applies to the server's own errors only
/// (`LspContextManagerCallbacks.recordAnalysisErrors`).
fn publish(state: &mut State<Lsp>, path: &Path) -> Option<Vec<u8>> {
    let uri = proxy::file_uri(path);
    let mut list = state
        .wire
        .diagnostics
        .get(&uri)
        .cloned()
        .unwrap_or_default();
    if let Some(raw) = state.plugins.get(path) {
        let errors: Vec<Value> = serde_json::from_str(raw.get()).unwrap_or_default();
        let caps = state.wire.caps.clone();
        let mut lines = |file: &Path| proxy::lines_of(state, file);
        list.extend(
            errors
                .iter()
                .filter_map(|error| lsp_plugins::diagnostic(error, &caps, &mut lines)),
        );
    }
    if list.is_empty() {
        if !state.wire.shown.remove(&uri) {
            return None;
        }
    } else {
        state.wire.shown.insert(uri.clone());
    }
    let message = json!({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics",
        "params": {"uri": uri, "diagnostics": list}});
    Some(message.to_string().into_bytes())
}

/// The IDE's answer to the server's `workspace/configuration`, as
/// `fetchClientConfigurationAndPerformDynamicRegistration` reads it: one
/// item per workspace folder, then the global one, else ignored. Only the
/// global item's `analysisExcludedFolders` (a string or a list of
/// strings, else none) reaches the roots (`_refreshAnalysisRoots`): the
/// first one seen is audited, and a later one that differs refreshes the
/// roots, which refuses for good.
fn configuration(state: &mut State<Lsp>, result: &Value) -> Effect {
    let excluded = match result.as_array() {
        Some(items) if items.len() == 1 + state.wire.folders.len() => {
            let global = items.last().expect("one item at least");
            if !(global.is_object() || global.is_null()) {
                state.refuse("an unreadable IDE configuration");
                return Effect::Forward;
            }
            match &global["analysisExcludedFolders"] {
                Value::String(one) => vec![one.clone()],
                Value::Array(list) if list.iter().all(Value::is_string) => list
                    .iter()
                    .filter_map(|item| item.as_str().map(str::to_owned))
                    .collect(),
                _ => Vec::new(),
            }
        }
        _ => match &state.wire.excluded {
            Some(excluded) => excluded.clone(),
            None => Vec::new(),
        },
    };
    match &state.wire.excluded {
        None => {
            // Absolute as they are, relative ones joined to each folder,
            // then normalized.
            let resolved = excluded
                .iter()
                .flat_map(|entry| {
                    if entry.starts_with('/') {
                        vec![normalize(Path::new(entry))]
                    } else {
                        state
                            .wire
                            .folders
                            .iter()
                            .map(|folder| normalize(&folder.join(entry)))
                            .collect()
                    }
                })
                .collect();
            state.wire.excluded = Some(excluded);
            Effect::Audit(resolved)
        }
        Some(first) if *first != excluded => {
            state.refuse("the IDE's excluded folders changed");
            Effect::Forward
        }
        Some(_) => Effect::Forward,
    }
}

/// `path` lexically normalized, as Dart's `Context.normalize`: `.`
/// dropped, `..` taking its parent, separators collapsed.
fn normalize(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                if !out.pop() {
                    out.push(part);
                }
            }
            Component::CurDir => {}
            _ => out.push(part),
        }
    }
    out
}

/// What the server's message tells; whether the IDE gets it.
fn observe_server(state: &mut State<Lsp>, message: &Value) -> bool {
    let params = &message["params"];
    match message["method"].as_str() {
        Some("window/workDoneProgress/create") => {
            if params["token"] == TOKEN {
                state.wire.started += 1;
                state.wire.progress_ids.insert(id_key(&message["id"]));
            }
        }
        Some("workspace/configuration") => {
            state.wire.config_ids.insert(id_key(&message["id"]));
        }
        Some("$/progress") => {
            if params["token"] == TOKEN && params["value"]["kind"] == "end" {
                state.wire.ended += 1;
                if state.wire.initialized {
                    state.idle();
                }
            }
        }
        // An error the server reports (a failed request, an analysis
        // exception it surfaces) may leave its results short.
        Some("window/showMessage") if params["type"] == 1 => {
            state.refuse(format!(
                "the language server reported an error: {}",
                params["message"].as_str().unwrap_or_default()
            ));
        }
        Some("textDocument/publishDiagnostics") => {
            if let Some(uri) = params["uri"].as_str() {
                let shown = match params["diagnostics"].as_array() {
                    Some(list) if !list.is_empty() => {
                        state.wire.diagnostics.insert(uri.to_owned(), list.clone());
                        true
                    }
                    _ => {
                        state.wire.diagnostics.remove(uri);
                        false
                    }
                };
                // A file with plugin rows gets the merged list in place
                // of the server's, never the server's first (no flicker).
                if let Some(path) = path_of_uri(uri)
                    && state.plugins.contains_key(&path)
                {
                    if let Some(frame) = publish(state, &path) {
                        state.outbox.push(frame);
                    }
                    return false;
                }
                if shown {
                    state.wire.shown.insert(uri.to_owned());
                } else {
                    state.wire.shown.remove(uri);
                }
            }
        }
        Some(method) if OUTLINES.contains(&method) => {
            let path = params["uri"].as_str().and_then(path_of_uri);
            return !path
                .is_some_and(|path| state.wire.synthetic.contains(&path) && !state.open(&path));
        }
        Some(_) => {}
        None => {
            if let Some(id) = message["id"].as_str()
                && id.starts_with(ID_PREFIX)
            {
                let echoed = match message.get("error") {
                    None => Ok(state.wire.mark()),
                    Some(error) => Err(format!("the server refused its echo: {error}")),
                };
                state.wire.echoes.insert(id.to_owned(), echoed);
                return false;
            }
        }
    }
    true
}

/// The frames of one pin, written under the writer lock, so the IDE's
/// documents are the ones the server holds:
/// * a file the IDE does not hold: `didOpen` with its bytes, then
///   `didClose`, which re-reads the disk (`onOverlayDestroyed`: a
///   `changeFile` in every driver). A moved file opens with a comment
///   appended that names this round, a text no file and no earlier
///   overlay held: `onOverlayCreated` finds the content updated, so it
///   also adds the file to the driver whose root analyzes it (`addFile`,
///   the call the server's own watcher makes for a new file, maybe not
///   yet). A file that vanished opens empty: its close re-reads its
///   absence for every importer, and its own analysis has nothing to
///   report (`LibraryAnalyzer` runs no lint on a file that does not
///   exist).
/// * a moved file the IDE holds: `didOpen` over the IDE's document with
///   the marked text, then a `didChange` back to the IDE's own text, both
///   at the IDE's version — the server's document ends as the IDE's, and
///   the file is added as above. The IDE sees two side effects, both
///   passing: an analysis the server ran over the marked text in between
///   may push that text's diagnostics, outline, closing labels or Flutter
///   outline before the restored text's replace them (a push names no
///   document version, so no filter can tell the two apart), and the
///   content change cancels a request the server was running on the
///   document (a rename or refactoring answers `ContentModified`, which
///   the IDE retries or reports). Only a file that appeared or vanished
///   while the IDE held it takes this path, once.
/// * any other file the IDE holds: nothing; its document is the server's.
fn pin_frames(state: &mut State<Lsp>, pin: &Pin, round: &str) -> Result<Vec<Value>, String> {
    let marked = |text: &str| format!("{text}\n// {round}:{}\n", std::process::id());
    let open = |uri: &str, version: &Value, text: String| {
        json!({"jsonrpc": "2.0", "method": "textDocument/didOpen",
            "params": {"textDocument": {"uri": uri, "languageId": "dart",
                                        "version": version, "text": text}}})
    };
    let held: Vec<&String> = state
        .docs
        .iter()
        .filter(|(_, doc)| doc.path.as_deref() == Some(pin.path.as_path()))
        .map(|(uri, _)| uri)
        .collect();
    match held.as_slice() {
        [] => {
            let text = match &pin.text {
                Some(text) if pin.moved => marked(text),
                Some(text) => text.clone(),
                None => String::new(),
            };
            let uri = proxy::file_uri(&pin.path);
            state.wire.synthetic.insert(pin.path.clone());
            Ok(vec![
                open(&uri, &json!(0), text),
                json!({"jsonrpc": "2.0", "method": "textDocument/didClose",
                    "params": {"textDocument": {"uri": uri}}}),
            ])
        }
        _ if !pin.moved => Ok(Vec::new()),
        [uri] => {
            let text = String::from_utf16(&state.docs[*uri].text)
                .map_err(|_| format!("{} is not plain UTF-16 in the IDE", pin.path.display()))?;
            let version = state
                .wire
                .versions
                .get(*uri)
                .filter(|version| version.is_i64())
                .ok_or_else(|| format!("{} has no version in the IDE", pin.path.display()))?;
            Ok(vec![
                open(uri, version, marked(&text)),
                json!({"jsonrpc": "2.0", "method": "textDocument/didChange",
                    "params": {"textDocument": {"uri": uri, "version": version},
                        "contentChanges": [{"text": text}]}}),
            ])
        }
        _ => Err(format!(
            "{} is open in the IDE under two names",
            pin.path.display()
        )),
    }
}

/// Pins `pins` and waits for an analysis cycle created after the first
/// pin's echo response, then for the server to be between cycles.
///
/// The server creates its analysis token on the busy status the pin's
/// change causes, and in practice writes that request just ahead of the
/// echo's response — a position that cannot tell it from a cycle that
/// predates the change. So the first round only registers the pins; a
/// cycle whose creation follows the first response proves an idle after
/// the change, and the second round's own pin (the same bytes, a cheap
/// re-analysis) supplies one when no other work does.
fn settle(session: &Session<Lsp>, pins: &[Pin]) -> Result<(), String> {
    let deadline = Instant::now() + SETTLE;
    let quiet = |state: &State<Lsp>| state.wire.quiet();
    let mut since = None;
    for round in 0..ATTEMPTS {
        drop(session.wait(deadline, quiet)?);
        let id = session.next_id();
        // The writer lock is the IDE's too: many pins go in chunks, the
        // IDE's messages between them, each chunk's frames built from the
        // documents as they stand when it is written.
        let chunks = proxy::chunks(pins);
        for (index, chunk) in chunks.iter().enumerate() {
            let mut writer = session.writer.lock();
            let stdin = writer
                .as_mut()
                .ok_or("the language server's stdin is closed")?;
            let mut state = session.state.lock();
            let mut frames = Vec::new();
            for pin in *chunk {
                frames.extend(pin_frames(&mut state, pin, &id)?);
            }
            if index + 1 == chunks.len() {
                frames.push(
                    json!({"jsonrpc": "2.0", "id": id, "method": "experimental/echo",
                    "params": {"dartq": id}}),
                );
            }
            drop(state);
            for frame in frames {
                write(stdin, frame.to_string().as_bytes())
                    .map_err(|error| format!("the language server took no pin: {error}"))?;
            }
        }
        let mark = {
            let mut state = session.wait(deadline, |state| state.wire.echoes.contains_key(&id))?;
            state.wire.echoes.remove(&id).expect("waited for")?
        };
        let first = *since.get_or_insert(mark);
        if round > 0 {
            // This round's busy may trail its response by the event loop.
            let grace = deadline.min(Instant::now() + CYCLE_GRACE);
            drop(session.wait(grace, |state| state.wire.started > first.started));
        }
        let state = session.wait(deadline, quiet)?;
        if state.wire.started > first.started {
            return Ok(());
        }
    }
    Err("no analysis cycle followed the pins".into())
}

#[cfg(test)]
mod tests {
    use std::io::BufReader;
    use std::os::unix::net::UnixStream;
    use std::path::Path;
    use std::sync::Arc;
    use std::time::Duration;

    use super::*;
    use crate::ide::proxy::tests::{common_cases, refusals, register_folder};
    use crate::ide::proxy::{file_uri, run_with};

    #[test]
    fn frames_round_trip_and_other_headers_are_skipped() {
        let mut wire = Vec::new();
        write(&mut wire, b"{\"a\":1}").expect("write");
        wire.extend_from_slice(
            b"Content-Type: application/vscode-jsonrpc\r\nContent-Length: 2\r\n\r\n{}",
        );
        let mut reader = BufReader::new(&wire[..]);
        assert_eq!(
            read(&mut reader).expect("read"),
            Frame::Message(b"{\"a\":1}".to_vec())
        );
        assert_eq!(
            read(&mut reader).expect("read"),
            Frame::Message(b"{}".to_vec())
        );
        assert_eq!(read(&mut reader).expect("read"), Frame::Eof);
    }

    #[test]
    fn a_broken_header_is_garbage_with_its_bytes() {
        let mut reader = BufReader::new(&b"hello\nworld"[..]);
        assert_eq!(
            read(&mut reader).expect("read"),
            Frame::Garbage(b"hello\n".to_vec())
        );
        let mut reader = BufReader::new(&b"Content-Length: x\r\n\r\n"[..]);
        assert!(matches!(
            read(&mut reader).expect("read"),
            Frame::Garbage(_)
        ));
    }

    #[test]
    fn server_args_whitelist_and_protocol() {
        let args: Vec<String> = ["--lsp", "--client-id=VS-Code", "--client-version=3.1"]
            .map(String::from)
            .into();
        let (argv, odd) = server_args(&args);
        assert_eq!(
            argv,
            [
                "language-server",
                "--client-id=VS-Code",
                "--client-version=3.1",
                "--protocol=lsp"
            ]
        );
        assert!(odd.is_empty());
        let args: Vec<String> = ["--lsp", "--enable-experiment=x", "--port=1"]
            .map(String::from)
            .into();
        let (argv, odd) = server_args(&args);
        assert_eq!(
            argv,
            [
                "language-server",
                "--enable-experiment=x",
                "--port=1",
                "--protocol=lsp"
            ]
        );
        assert_eq!(odd, ["--enable-experiment=x", "--port=1"]);
        let (argv, _) = server_args(&["--protocol=lsp".to_owned()]);
        assert_eq!(argv, ["language-server", "--protocol=lsp"]);
        // The stock command's own spelling is not repeated.
        let args: Vec<String> = ["language-server", "--protocol=lsp"]
            .map(String::from)
            .into();
        let (argv, odd) = server_args(&args);
        assert_eq!(argv, ["language-server", "--protocol=lsp"]);
        assert!(odd.is_empty());
    }

    fn observe(state: &mut State<Lsp>, message: &Value) -> bool {
        observe_server(state, message)
    }

    /// Responses to the proxy's own requests never reach the IDE, and
    /// mark the progress counters at their place in the stream; every
    /// other response does.
    #[test]
    fn own_responses_are_swallowed() {
        let mut state = State::<Lsp>::default();
        state.wire.started = 2;
        state.wire.ended = 1;
        assert!(!observe(
            &mut state,
            &json!({"jsonrpc": "2.0", "id": "dartq-0", "result": {}})
        ));
        let mark = state.wire.echoes["dartq-0"].clone().expect("a result");
        assert_eq!((mark.started, mark.ended), (2, 1));
        assert!(observe(
            &mut state,
            &json!({"jsonrpc": "2.0", "id": 7, "result": null})
        ));
        assert!(observe(
            &mut state,
            &json!({"jsonrpc": "2.0", "id": "x-1", "result": null})
        ));
    }

    /// The outline family of a document only the proxy opened is
    /// dropped; once the IDE opens it, it flows again, and documents the
    /// proxy never touched always flow.
    #[test]
    fn synthetic_outlines_are_dropped() {
        let mut state = State::<Lsp>::default();
        state.wire.synthetic.insert("/w/a.dart".into());
        for method in OUTLINES {
            let outline = |uri: &str| json!({"method": method, "params": {"uri": uri}});
            assert!(
                !observe(&mut state, &outline("file:///w/a.dart")),
                "{method}"
            );
            assert!(
                observe(&mut state, &outline("file:///w/b.dart")),
                "{method}"
            );
        }
        observe_ide(
            &mut state,
            &json!({"method": "textDocument/didOpen", "params": {"textDocument":
                {"uri": "file:///w/a.dart", "languageId": "dart", "version": 1, "text": ""}}}),
        );
        assert!(observe(
            &mut state,
            &json!({"method": "dart/textDocument/publishOutline", "params": {"uri": "file:///w/a.dart"}})
        ));
    }

    /// The fast path still sees what matters: outlines only while the
    /// proxy holds documents, and every watched method.
    #[test]
    fn the_server_fast_path_keeps_the_outline_rule() {
        let state = Mutex::new(State::<Lsp>::default());
        let outline = json!({"method": "dart/textDocument/publishOutline",
            "params": {"uri": "file:///w/a.dart"}})
        .to_string();
        assert!(Lsp::server_message(&state, outline.as_bytes()));
        state.lock().wire.synthetic.insert("/w/a.dart".into());
        assert!(!Lsp::server_message(&state, outline.as_bytes()));
        let diagnostics = json!({"method": "textDocument/publishDiagnostics",
            "params": {"uri": "file:///w/b.dart", "diagnostics": [{"code": "x"}]}})
        .to_string();
        assert!(Lsp::server_message(&state, diagnostics.as_bytes()));
        assert_eq!(state.lock().wire.reported(), [PathBuf::from("/w/b.dart")]);
    }

    /// The analysis cycle counters: a create of the analysis token opens
    /// one, its `end` closes it, other tokens count for nothing; the
    /// first close after `initialized` is the first idle.
    #[test]
    fn progress_cycles_count_only_the_analysis_token() {
        let mut state = State::<Lsp>::default();
        state.wire.initialized = true;
        let create = |id: u64, token: &str| json!({"id": id, "method": "window/workDoneProgress/create", "params": {"token": token}});
        let progress = |token: &str, kind: &str| json!({"method": "$/progress", "params": {"token": token, "value": {"kind": kind}}});
        observe(&mut state, &create(1, "other"));
        observe(&mut state, &progress("other", "end"));
        assert_eq!(
            (state.wire.started, state.wire.ended, state.first_idle),
            (0, 0, None)
        );
        observe(&mut state, &create(2, TOKEN));
        assert!(!state.wire.quiet());
        observe(&mut state, &progress(TOKEN, "begin"));
        observe(&mut state, &progress(TOKEN, "end"));
        assert!(state.wire.quiet());
        assert!(state.first_idle.is_some());
        observe_ide(
            &mut state,
            &json!({"id": 2, "error": {"code": 1, "message": "no"}}),
        );
        assert!(
            !state.refusals.is_empty(),
            "a refused token refuses the session"
        );
    }

    /// VS Code's `initialize` over one folder, `edit` applied to it.
    fn initialize(edit: impl FnOnce(&mut Value)) -> Value {
        let mut message = json!({"id": 1, "method": "initialize", "params": {
            "workspaceFolders": [{"uri": "file:///w", "name": "w"}],
            "capabilities": {"window": {"workDoneProgress": true},
                "textDocument": {"publishDiagnostics":
                    {"relatedInformation": true, "codeDescriptionSupport": true}}},
            "initializationOptions": {}}});
        edit(&mut message["params"]);
        message
    }

    fn initialized() -> State<Lsp> {
        let mut state = State::default();
        observe_ide(&mut state, &initialize(|_| {}));
        observe_server(
            &mut state,
            &json!({"id": 5, "method": "workspace/configuration",
            "params": {"items": [{"section": "dart"}]}}),
        );
        observe_ide(&mut state, &json!({"id": 5, "result": [{}]}));
        assert_eq!(
            observe_ide(&mut state, &json!({"method": "initialized"})),
            Effect::Baseline {
                roots: vec![PathBuf::from("/w")],
                excluded: Vec::new()
            }
        );
        register_folder(&mut state, "/w");
        state.first_idle = Some(1);
        state
    }

    /// Each admission rule refuses on its own.
    #[test]
    fn the_admission_matrix() {
        assert_eq!(refusals(&initialized(), "/w"), Vec::<String>::new());
        assert_eq!(initialized().wire.folders, [PathBuf::from("/w")]);
        assert_eq!(
            observe_ide(&mut initialized(), &json!({"method": "initialized"})),
            Effect::Forward,
            "one baseline"
        );

        let mut cases = common_cases::<Lsp>();
        let lsp: Vec<(&str, Box<dyn Fn(&mut State<Lsp>)>)> = vec![
            ("only open", Box::new(|s| s.wire.only_open = true)),
            ("related", Box::new(|s| s.wire.related = false)),
            (
                "code description",
                Box::new(|s| s.wire.code_description = false),
            ),
            ("config", Box::new(|s| s.wire.config_seen = false)),
            (
                "exclusions changed",
                Box::new(|s| {
                    observe_server(
                        s,
                        &json!({"id": 6, "method": "workspace/configuration",
                        "params": {"items": [{"section": "dart"}, {"section": "dart"}]}}),
                    );
                    observe_ide(
                        s,
                        &json!({"id": 6, "result": [{}, {"analysisExcludedFolders": ["gen"]}]}),
                    );
                }),
            ),
            (
                "folders changed",
                Box::new(|s| {
                    observe_ide(
                        s,
                        &json!({"method": "workspace/didChangeWorkspaceFolders",
                        "params": {}}),
                    );
                }),
            ),
            (
                "unfollowable edit",
                Box::new(|s| {
                    observe_ide(
                        s,
                        &json!({"method": "textDocument/didChange", "params": {
                        "textDocument": {"uri": "file:///w/x.dart", "version": 2},
                        "contentChanges": [{"text": "x"}]}}),
                    );
                }),
            ),
        ];
        cases.extend(lsp);
        for (name, mutate) in cases {
            let mut state = initialized();
            mutate(&mut state);
            assert!(!refusals(&state, "/w").is_empty(), "{name}");
        }
        let edits: Vec<(&str, Box<dyn Fn(&mut Value)>)> = vec![
            (
                "no workDoneProgress",
                Box::new(|params| params["capabilities"]["window"] = json!({})),
            ),
            (
                "two folders",
                Box::new(|params| {
                    params["workspaceFolders"] = json!([{"uri": "file:///w", "name": "w"},
                        {"uri": "file:///w/sub", "name": "sub"}]);
                }),
            ),
        ];
        for (name, edit) in edits {
            let mut state = State::<Lsp>::default();
            observe_ide(&mut state, &initialize(edit));
            assert!(!state.refusals.is_empty(), "{name}");
        }
    }

    /// The server's own reading of the exclusions: the global item only,
    /// relative entries joined to the folder and normalized, no glob
    /// meaning; a folder item's exclusions and a result of the wrong
    /// length count for nothing.
    #[test]
    fn exclusions_resolve_as_the_server_resolves_them() {
        let configured = |result: Value| {
            let mut state = State::<Lsp>::default();
            observe_ide(&mut state, &initialize(|_| {}));
            observe_server(
                &mut state,
                &json!({"id": "c", "method": "workspace/configuration"}),
            );
            let effect = observe_ide(&mut state, &json!({"id": "c", "result": result}));
            (state, effect)
        };
        let (state, effect) = configured(json!([{"analysisExcludedFolders": ["x"]},
            {"analysisExcludedFolders": ["gen", "/abs/x", "a/../b", ".dart_tool/**"]}]));
        assert!(state.refusals.is_empty());
        assert_eq!(
            effect,
            Effect::Audit(vec![
                "/w/gen".into(),
                "/abs/x".into(),
                "/w/b".into(),
                "/w/.dart_tool/**".into()
            ])
        );
        let (_, effect) = configured(json!([{}, {"analysisExcludedFolders": "one"}]));
        assert_eq!(effect, Effect::Audit(vec!["/w/one".into()]));
        let (_, effect) = configured(json!([{}, {"analysisExcludedFolders": ["a", 1]}]));
        assert_eq!(effect, Effect::Audit(Vec::new()), "a mixed list is none");
        let (_, effect) = configured(json!([{"analysisExcludedFolders": ["gen"]}]));
        assert_eq!(
            effect,
            Effect::Audit(Vec::new()),
            "a short result is ignored"
        );
        let (state, _) = configured(json!([{}, 7]));
        assert!(!state.refusals.is_empty(), "an unreadable global item");
    }

    /// A server error notification refuses for good; its warnings and
    /// infos do not.
    #[test]
    fn server_errors_refuse() {
        let mut state = initialized();
        let shown = |kind: u64| {
            json!({"method": "window/showMessage",
            "params": {"type": kind, "message": "m"}})
        };
        for kind in [2, 3, 4] {
            assert!(observe(&mut state, &shown(kind)));
        }
        assert!(state.refusals.is_empty());
        assert!(observe(&mut state, &shown(1)), "the IDE still sees it");
        assert!(!state.refusals.is_empty());
    }

    /// The IDE's documents follow its edits.
    #[test]
    fn documents_follow_open_change_close() {
        let mut state = initialized();
        observe_ide(
            &mut state,
            &json!({"method": "textDocument/didOpen", "params": {"textDocument":
            {"uri": "file:///w/a%20b.dart", "languageId": "dart", "version": 1, "text": "ab\n"}}}),
        );
        observe_ide(
            &mut state,
            &json!({"method": "textDocument/didChange", "params": {
            "textDocument": {"uri": "file:///w/a%20b.dart", "version": 2},
            "contentChanges": [{"range": {"start": {"line": 0, "character": 1},
                "end": {"line": 0, "character": 2}}, "text": "😀"}]}}),
        );
        let doc = &state.docs["file:///w/a%20b.dart"];
        assert_eq!(doc.path.as_deref(), Some(Path::new("/w/a b.dart")));
        assert_eq!(String::from_utf16(&doc.text).expect("UTF-16"), "a😀\n");
        observe_ide(
            &mut state,
            &json!({"method": "textDocument/didClose",
            "params": {"textDocument": {"uri": "file:///w/a%20b.dart"}}}),
        );
        assert!(state.docs.is_empty());
        assert_eq!(state.edits, 3);
        assert!(state.refusals.is_empty());
    }

    /// A pin opens and closes a file the IDE does not hold — a moved one
    /// with a text no file holds, so the server adds it; a vanished one
    /// empty. A moved file the IDE holds is re-opened marked at the IDE's
    /// version and changed back to the IDE's text; any other held file is
    /// left alone.
    #[test]
    fn pins_add_moved_files_and_leave_the_ides_documents_as_they_were() {
        let mut state = initialized();
        let pin = |path: &str, text: Option<&str>, moved: bool| Pin {
            path: PathBuf::from(path),
            text: text.map(str::to_owned),
            moved,
        };
        let text = |frame: &Value| frame["params"]["textDocument"]["text"].clone();

        let frames = pin_frames(&mut state, &pin("/w/a.dart", Some("int a;\n"), false), "r")
            .expect("frames");
        assert_eq!(frames.len(), 2);
        assert_eq!(text(&frames[0]), "int a;\n");
        assert_eq!(frames[1]["method"], "textDocument/didClose");
        assert!(state.wire.synthetic.contains(Path::new("/w/a.dart")));

        let frames = pin_frames(&mut state, &pin("/w/n.dart", Some("int n;\n"), true), "r1")
            .expect("frames");
        let opened = text(&frames[0]);
        let opened = opened.as_str().expect("a text");
        assert!(
            opened.starts_with("int n;\n") && opened.contains("r1:"),
            "{opened}"
        );
        assert_eq!(frames[1]["method"], "textDocument/didClose");

        let frames = pin_frames(&mut state, &pin("/w/gone.dart", None, true), "r").expect("frames");
        assert_eq!(text(&frames[0]), "");
        assert_eq!(frames[1]["method"], "textDocument/didClose");

        observe_ide(
            &mut state,
            &json!({"method": "textDocument/didOpen", "params": {"textDocument":
            {"uri": "file:///w/h.dart", "languageId": "dart", "version": 7, "text": "int h;\n"}}}),
        );
        let held = pin("/w/h.dart", Some("int h;\n"), false);
        assert!(
            pin_frames(&mut state, &held, "r")
                .expect("frames")
                .is_empty()
        );
        let held = pin("/w/h.dart", Some("int h;\n"), true);
        let frames = pin_frames(&mut state, &held, "r2").expect("frames");
        assert_eq!(frames[0]["method"], "textDocument/didOpen");
        assert_eq!(
            frames[0]["params"]["textDocument"]["uri"],
            "file:///w/h.dart"
        );
        assert_eq!(frames[0]["params"]["textDocument"]["version"], 7);
        assert!(text(&frames[0]).as_str().expect("a text").contains("r2:"));
        assert_eq!(frames[1]["method"], "textDocument/didChange");
        assert_eq!(frames[1]["params"]["textDocument"]["version"], 7);
        assert_eq!(
            frames[1]["params"]["contentChanges"],
            json!([{"text": "int h;\n"}])
        );
        assert!(!state.wire.synthetic.contains(Path::new("/w/h.dart")));

        state.docs.insert(
            "file:///w/H.dart".into(),
            Doc {
                path: Some(PathBuf::from("/w/h.dart")),
                text: "int h;\n".encode_utf16().collect(),
            },
        );
        assert!(
            pin_frames(&mut state, &held, "r").is_err(),
            "two names, no guess"
        );
    }

    /// An offloaded session over `root`: initialized, its options file
    /// the sidecar's.
    fn offloaded(root: &Path) -> State<Lsp> {
        let mut state = initialized();
        state.offload = Some(super::super::offload::Offload::idle(
            &root.join("analysis_options.yaml"),
            &[root.to_str().expect("UTF-8")],
            &[],
        ));
        state
    }

    const OPTIONS: &str = "plugins:\n  p:\n    path: ../p\nlinter:\n  rules: [a]\n";
    const BLANK: &str = "        \n    \n          ....\nlinter:\n  rules: [a]\n";

    fn rewritten(effect: Effect) -> Value {
        match effect {
            Effect::Rewrite(bytes) => serde_json::from_slice(&bytes).expect("JSON"),
            other => panic!("not rewritten: {other:?}"),
        }
    }

    /// The server never sees the options file's plugins: the IDE's open,
    /// edits and close of it reach the server as the text blanked (the
    /// close as the disk's text, the overlay kept); the IDE's own text is
    /// what the proxy tracks.
    #[test]
    fn the_options_document_reaches_the_server_blanked() {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = std::fs::canonicalize(tmp.path()).expect("real");
        let options = root.join("analysis_options.yaml");
        let disk = "plugins:\n  p: ^1.0.0\n";
        std::fs::write(&options, disk).expect("write");
        let blank = BLANK.replace("....", "    ");
        let uri = proxy::file_uri(&options);
        let mut state = offloaded(&root);
        let opened = rewritten(observe_ide(
            &mut state,
            &json!({"method": "textDocument/didOpen", "params": {"textDocument":
                {"uri": uri, "languageId": "yaml", "version": 3, "text": OPTIONS}}}),
        ));
        assert_eq!(opened["params"]["textDocument"]["text"], blank);
        assert_eq!(opened["params"]["textDocument"]["version"], 3);
        let held = String::from_utf16(&state.docs[&uri].text).expect("UTF-16");
        assert_eq!(held, OPTIONS, "the proxy keeps the IDE's text");
        let changed = rewritten(observe_ide(
            &mut state,
            &json!({"method": "textDocument/didChange", "params": {
                "textDocument": {"uri": uri, "version": 4},
                "contentChanges": [{"range": {"start": {"line": 3, "character": 0},
                    "end": {"line": 3, "character": 0}}, "text": "# x\n"}]}}),
        ));
        assert_eq!(changed["method"], "textDocument/didChange");
        assert_eq!(changed["params"]["textDocument"]["version"], 4);
        let text = changed["params"]["contentChanges"][0]["text"]
            .as_str()
            .expect("text");
        let held = String::from_utf16(&state.docs[&uri].text).expect("UTF-16");
        assert!(held.contains("# x"));
        assert_eq!(Some(text.to_owned()), super::super::offload::blanked(&held));
        let closed = rewritten(observe_ide(
            &mut state,
            &json!({"method": "textDocument/didClose", "params": {"textDocument": {"uri": uri}}}),
        ));
        assert_eq!(
            closed["method"], "textDocument/didChange",
            "the overlay stays"
        );
        assert_eq!(
            closed["params"]["contentChanges"][0]["text"],
            " ".repeat(8) + "\n" + &" ".repeat(11) + "\n"
        );
        assert_eq!(state.wire.options_version, Some(4));
        // Other documents go as they came.
        let other = observe_ide(
            &mut state,
            &json!({"method": "textDocument/didOpen", "params": {"textDocument":
                {"uri": proxy::file_uri(&root.join("lib/a.dart")), "languageId": "dart",
                 "version": 1, "text": "int a = 0;\n"}}}),
        );
        assert_eq!(other, Effect::Forward);
        // The proxy's own overlay: opened, then changed; withdrawn by a
        // close and a rebuild of the contexts.
        let mut state = offloaded(&root);
        let first: Value =
            serde_json::from_slice(&Lsp::set_options(&mut state, &options, "a")).expect("JSON");
        assert_eq!(first["method"], "textDocument/didOpen");
        let next: Value =
            serde_json::from_slice(&Lsp::set_options(&mut state, &options, "b")).expect("JSON");
        assert_eq!(next["params"]["textDocument"]["version"], 1);
        let frames: Vec<Value> = Lsp::withdraw(&mut state, &options, "dartq-9")
            .iter()
            .map(|frame| serde_json::from_slice(frame).expect("JSON"))
            .collect();
        assert_eq!(frames[0]["method"], "textDocument/didClose");
        assert_eq!(
            frames[1],
            json!({"jsonrpc": "2.0", "id": "dartq-9", "method": "dart/reanalyze"})
        );
    }

    /// A file with plugin rows gets one list, the server's then the
    /// sidecar's, in place of the server's; without plugin rows the
    /// server's list passes as it came; an empty merge is sent only to
    /// clear what the IDE shows.
    #[test]
    fn diagnostics_merge_server_first_without_flicker() {
        let root = PathBuf::from("/w");
        let mut state = offloaded(&root);
        let a = "file:///w/lib/a.dart";
        let core = json!({"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}},
            "severity": 2, "code": "core", "source": "dart", "message": "c"});
        let publish = |list: Value| {
            json!({"method": "textDocument/publishDiagnostics",
            "params": {"uri": a, "diagnostics": list}})
        };
        assert!(observe(&mut state, &publish(json!([core.clone()]))));
        assert!(state.outbox.is_empty());
        let plugin = r#"[{"severity":"INFO","type":"LINT","location":{"file":"/w/lib/a.dart","offset":4,"length":3,"startLine":1,"startColumn":5,"endLine":1,"endColumn":8},"message":"p","code":"plug","hasFix":true}]"#;
        state.plugins.insert(
            "/w/lib/a.dart".into(),
            serde_json::value::RawValue::from_string(plugin.into()).expect("raw"),
        );
        let merged: Value =
            serde_json::from_slice(&publish_of(&mut state, "/w/lib/a.dart")).expect("JSON");
        let codes: Vec<&str> = merged["params"]["diagnostics"]
            .as_array()
            .expect("list")
            .iter()
            .map(|d| d["code"].as_str().expect("code"))
            .collect();
        assert_eq!(codes, ["core", "plug"]);
        assert!(
            !observe(&mut state, &publish(json!([]))),
            "the server's empty list is replaced"
        );
        let replaced: Value =
            serde_json::from_slice(&state.outbox.pop().expect("a merge")).expect("JSON");
        assert_eq!(replaced["params"]["diagnostics"][0]["code"], "plug");
        state.plugins.clear();
        assert!(
            super::publish(&mut state, Path::new("/w/lib/a.dart")).is_some(),
            "clears the IDE's list"
        );
        assert!(
            super::publish(&mut state, Path::new("/w/lib/a.dart")).is_none(),
            "nothing left to clear"
        );
    }

    fn publish_of(state: &mut State<Lsp>, path: &str) -> Vec<u8> {
        super::publish(state, Path::new(path)).expect("a frame")
    }

    /// A code action on an analyzed Dart file of an offloaded session is
    /// asked of the sidecar too, at the server's offsets, once it is
    /// ready; anything else goes to the server alone.
    #[test]
    fn code_actions_ask_the_sidecar_at_the_servers_offsets() {
        let root = PathBuf::from("/w");
        let mut state = offloaded(&root);
        state.wire.caps = Caps::of(
            &json!({"textDocument": {"codeAction":
                {"codeActionLiteralSupport": {"codeActionKind": {"valueSet": ["quickfix", "refactor"]}}}}}),
            super::lsp_plugins::Line::V3_12,
        );
        observe_ide(
            &mut state,
            &json!({"method": "textDocument/didOpen", "params": {"textDocument":
                {"uri": "file:///w/lib/a.dart", "languageId": "dart", "version": 1, "text": "ab\ncdef\n"}}}),
        );
        let request = json!({"id": 7, "method": "textDocument/codeAction", "params": {
            "textDocument": {"uri": "file:///w/lib/a.dart"},
            "range": {"start": {"line": 1, "character": 1}, "end": {"line": 1, "character": 3}},
            "context": {"diagnostics": []}}});
        assert_eq!(
            observe_ide(&mut state, &request),
            Effect::Forward,
            "not ready"
        );
        let ask = lsp_plugins::Ask {
            path: "/w/lib/a.dart".into(),
            start: (1, 1),
            only: Some(vec!["quickfix".into()]),
            lines: std::sync::Arc::new(crate::ide::text::LineInfo::of(
                &"ab\ncdef\n".encode_utf16().collect::<Vec<_>>(),
            )),
            offset: 4,
            length: 2,
        };
        assert_eq!(
            requests(&ask),
            [(
                "edit.getFixes",
                json!({"file": "/w/lib/a.dart", "offset": 4})
            )]
        );
    }

    /// The fake IDE of the live test: VS Code's capabilities, every server
    /// request answered, every message kept.
    struct Ide {
        to: Arc<Mutex<UnixStream>>,
        inbox: std::sync::mpsc::Receiver<Value>,
        seen: Vec<Value>,
        sent: u64,
    }

    impl Ide {
        fn start(input: UnixStream, output: UnixStream) -> Self {
            let to = Arc::new(Mutex::new(input));
            let (send, inbox) = std::sync::mpsc::channel();
            let answer = Arc::clone(&to);
            std::thread::spawn(move || {
                let mut reader = BufReader::new(output);
                while let Ok(Frame::Message(body)) = read(&mut reader) {
                    let message: Value = serde_json::from_slice(&body).expect("JSON");
                    if let (Some(method), Some(id)) =
                        (message["method"].as_str(), message.get("id"))
                    {
                        let result = if method == "workspace/configuration" {
                            json!(vec![
                                json!({});
                                message["params"]["items"]
                                    .as_array()
                                    .map_or(1, Vec::len)
                            ])
                        } else {
                            Value::Null
                        };
                        let reply = json!({"jsonrpc": "2.0", "id": id, "result": result});
                        // A server that exits mid-request leaves no one to
                        // answer: the test reads what it sent before.
                        if write(&mut *answer.lock(), reply.to_string().as_bytes()).is_err() {
                            return;
                        }
                    }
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

        fn send(&self, message: &Value) {
            write(&mut *self.to.lock(), message.to_string().as_bytes()).expect("send");
        }

        fn request(&mut self, method: &str, params: Value) -> Value {
            self.sent += 1;
            let id = self.sent;
            self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
            loop {
                let message = self
                    .inbox
                    .recv_timeout(Duration::from_secs(60))
                    .expect("an answer");
                self.seen.push(message.clone());
                if message["id"] == id && message.get("method").is_none() {
                    return message;
                }
            }
        }

        fn notify(&self, method: &str, params: Value) {
            self.send(&json!({"jsonrpc": "2.0", "method": method, "params": params}));
        }

        fn drain(&mut self) {
            while let Ok(message) = self.inbox.try_recv() {
                self.seen.push(message);
            }
        }
    }

    /// The resident path's report over `root`, once the code table it
    /// teaches (the rebuild's) holds every code it reports.
    fn taught(sdk: &crate::support::Sdk, root: &Path, aims: &[Aim]) -> crate::report::Report {
        let report = crate::ide::legacy::tests::oracle(sdk, root, aims);
        // The code table lands off the reader thread.
        let codes = super::super::rows::codes_path(&sdk.version.to_string());
        for _ in 0..100 {
            let known = super::super::rows::load(&sdk.version.to_string());
            if report.rows.iter().all(|row| known.contains_key(&row.code)) {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(codes.is_file(), "the code table was written");
        report
    }

    /// A proxied language server over `root` with a fake VS Code in
    /// front, initialized.
    fn vscode(dart: &Path, root: &Path) -> (Ide, std::thread::JoinHandle<u8>) {
        let (proxy_in, ide_out) = UnixStream::pair().expect("pair");
        let (ide_in, proxy_out) = UnixStream::pair().expect("pair");
        let proxy = {
            let dart = dart.to_path_buf();
            std::thread::spawn(move || {
                run_with::<Lsp>(
                    &dart,
                    &["--lsp".into(), "--client-id=test".into()],
                    proxy_in,
                    proxy_out,
                )
            })
        };
        let mut ide = Ide::start(ide_out, ide_in);
        let uri = file_uri(root);
        ide.request(
            "initialize",
            json!({"processId": std::process::id(), "rootUri": uri,
                "workspaceFolders": [{"uri": uri, "name": "fx"}],
                "capabilities": {"window": {"workDoneProgress": true},
                    "workspace": {"configuration": true, "workspaceFolders": true},
                    "textDocument": {"publishDiagnostics": {"relatedInformation": true,
                        "codeDescriptionSupport": true, "tagSupport": {"valueSet": [1, 2]}}}},
                "initializationOptions": {"closingLabels": true, "outline": true, "flutterOutline": true}}),
        );
        ide.notify("initialized", json!({}));
        (ide, proxy)
    }

    /// Each break of path identity refuses its LSP session for good
    /// ([`crate::ide::legacy::tests::path_identity_refuses`]).
    #[test]
    #[ignore = "drives a Dart 3.12 or 3.13 language server; run with DARTQ_IDE=1 and XDG_CACHE_HOME set to a scratch dir"]
    fn live_path_identity_breaks_refuse() {
        for paths in crate::ide::legacy::tests::PATH_BREAKS {
            let Some((dart, sdk, root)) = crate::ide::legacy::tests::live_fixture() else {
                return;
            };
            let aims = [Aim::Dir(root.clone())];
            let oracle = || taught(&sdk, &root, &aims);
            let (mut ide, proxy) = vscode(&dart, &root);
            let ask = || super::super::ask(&root, &aims, &sdk);
            crate::ide::legacy::tests::first_answer(ask).expect("the first idle answers");
            crate::ide::legacy::tests::path_identity_refuses(&root, paths, ask, oracle);
            ide.request("shutdown", Value::Null);
            ide.notify("exit", Value::Null);
            let _ = ide.to.lock().shutdown(std::net::Shutdown::Write);
            assert_eq!(proxy.join().expect("the proxy"), 0);
        }
    }

    /// Each of the baseline cases over its own LSP session
    /// ([`crate::ide::legacy::tests::baseline_case`]).
    #[test]
    #[ignore = "drives a Dart 3.12 or 3.13 language server; run with DARTQ_IDE=1 and XDG_CACHE_HOME set to a scratch dir"]
    fn live_baseline_inputs() {
        for case in crate::ide::legacy::tests::BASELINE_CASES {
            let Some((dart, sdk, root)) = crate::ide::legacy::tests::live_fixture() else {
                return;
            };
            crate::ide::legacy::tests::prepare(&root, case);
            let aims = [Aim::Dir(root.clone())];
            let oracle = || taught(&sdk, &root, &aims);
            let (mut ide, proxy) = vscode(&dart, &root);
            let ask = || super::super::ask(&root, &aims, &sdk);
            crate::ide::legacy::tests::baseline_case(&root, case, ask, oracle);
            ide.request("shutdown", Value::Null);
            ide.notify("exit", Value::Null);
            let _ = ide.to.lock().shutdown(std::net::Shutdown::Write);
            assert_eq!(proxy.join().expect("the proxy"), 0);
        }
    }

    /// The live round trip: a Dart 3.12 or 3.13 language server behind the
    /// proxy, a fake VS Code in front, and every answer checked against
    /// the resident path's report over the same tree.
    #[test]
    #[ignore = "drives a Dart 3.12 or 3.13 language server; run with DARTQ_IDE=1 and XDG_CACHE_HOME set to a scratch dir"]
    fn live_answers_match_the_resident_server() {
        let Some((dart, sdk, root)) = crate::ide::legacy::tests::live_fixture() else {
            return;
        };
        assert!(
            crate::ide::mode() != crate::ide::Mode::Off,
            "run with DARTQ_IDE=1 (the resident server learns the code table)"
        );
        let aims = [Aim::Dir(root.clone())];
        let oracle = || taught(&sdk, &root, &aims);
        let ask = || super::super::ask(&root, &aims, &sdk);
        let write_file = |path: &str, text: &str| {
            std::fs::write(root.join(path), text).expect("write");
        };

        let (mut ide, proxy) = vscode(&dart, &root);

        // Nothing learned yet: the first answer rebuilds its rows through
        // the version's seed table alone.
        let _ = std::fs::remove_file(super::super::rows::codes_path(&sdk.version.to_string()));
        let first = crate::ide::legacy::tests::first_answer(ask);
        let expected = oracle();
        assert_eq!(first.expect("the first idle answers"), expected);

        // A disk edit the IDE never saw: pinned, settled, answered.
        write_file(
            "lib/b.dart",
            "int bValue() => 1;\nclass B {}\nint broken = 's';\n",
        );
        let expected = oracle();
        assert_ne!(expected.rows.len(), 8);
        assert_eq!(ask().expect("an edit on disk answers"), expected);

        // A clean open document answers; a dirty one refuses.
        let a = root.join("lib/a.dart");
        let a_uri = file_uri(&a);
        let text = std::fs::read_to_string(&a).expect("a.dart");
        ide.notify(
            "textDocument/didOpen",
            json!({"textDocument":
            {"uri": a_uri, "languageId": "dart", "version": 1, "text": text}}),
        );
        assert_eq!(ask().expect("a clean document answers"), expected);
        ide.notify(
            "textDocument/didChange",
            json!({"textDocument": {"uri": a_uri, "version": 2},
            "contentChanges": [{"range": {"start": {"line": 0, "character": 0},
                "end": {"line": 0, "character": 0}}, "text": "// dirty\n"}]}),
        );
        let dirty = ask().expect_err("a dirty document refuses");
        assert!(dirty.contains("unsaved"), "{dirty}");
        ide.notify(
            "textDocument/didChange",
            json!({"textDocument": {"uri": a_uri, "version": 3},
            "contentChanges": [{"text": text}]}),
        );
        assert_eq!(ask().expect("a reverted document answers"), expected);

        // Files that appear or vanish: pinned, added to (or re-read by)
        // their context, answered; a non-Dart input sticks to refusal.
        crate::ide::legacy::tests::moved_files_answer(&root, ask, oracle, |path| {
            let text = std::fs::read_to_string(root.join(path)).expect("read");
            let uri = file_uri(&root.join(path));
            ide.notify(
                "textDocument/didOpen",
                json!({"textDocument":
                {"uri": uri, "languageId": "dart", "version": 1, "text": text}}),
            );
            let answer = ask();
            ide.notify(
                "textDocument/didClose",
                json!({"textDocument": {"uri": uri}}),
            );
            answer
        });

        ide.request("shutdown", Value::Null);
        ide.notify("exit", Value::Null);
        let _ = ide.to.lock().shutdown(std::net::Shutdown::Write);
        ide.drain();
        assert_eq!(proxy.join().expect("the proxy"), 0);
        ide.drain();
        for message in &ide.seen {
            assert!(
                !message["id"]
                    .as_str()
                    .is_some_and(|id| id.starts_with(ID_PREFIX)),
                "an injected response reached the IDE: {message}"
            );
            assert_ne!(message["method"], "window/showMessage", "{message}");
        }
        assert!(
            !crate::ide::endpoint_path(&root).exists(),
            "the endpoint is gone with the session"
        );
    }
}
