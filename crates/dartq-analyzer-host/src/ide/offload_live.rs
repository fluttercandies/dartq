//! The plugin offload against real Dart 3.12 and 3.13 servers: one
//! fixture workspace with a path plugin — `testdata/offload_lints`
//! (`analysis_server_plugin` 0.3.14) on 3.12, the sidecar's
//! `testdata/settle_lints` (0.3.26) on 3.13 — analyzed by
//! the stock server (which runs the plugin itself) and by an offloaded
//! proxy session, under each protocol. What the IDE ends up with —
//! diagnostics, fixes, assists — must be the same; the CLI's answer must
//! be `dart analyze`'s; and a killed sidecar must leave the IDE with the
//! server's own plugin rows.
//!
//! Run with `DARTQ_IDE=1`, `XDG_CACHE_HOME` set to a scratch directory,
//! and the plugin's dependencies in the pub cache (`analysis_server_plugin`
//! 0.3.14, `analyzer` 12.1.0, `analyzer_plugin` 0.14.8 for 3.12; 0.3.26,
//! 14.7.0, 0.14.20 for 3.13).

use std::collections::BTreeMap;
use std::io::{BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde_json::{Value, json};

use super::legacy::Legacy;
use super::lsp::{Frame, Lsp};
use super::proxy::{file_uri, run_with};
use crate::Aim;
use crate::support::Sdk;

const PLUGIN_CODES: [&str; 2] = ["no_bools", "no_tens"];
const SETTLE: Duration = Duration::from_mins(8);
const QUIET: Duration = Duration::from_secs(5);

/// A Dart 3.12 or 3.13 SDK and the fixture workspace with that line's
/// plugin, or `None` (skipped).
fn fixture() -> Option<(PathBuf, Sdk, PathBuf)> {
    let (dart, sdk, _) = super::legacy::tests::live_fixture()?;
    // The proxy's lines are not all the sidecar's: elsewhere the session
    // refuses the plugins ([`super::offload::admit`]), never settling.
    if !crate::sidecar::build::verified_sdk(&sdk.version.to_string()) {
        eprintln!("skipped: Dart {} is not a plugin sidecar line", sdk.version);
        return None;
    }
    let base = std::fs::canonicalize(tempfile::tempdir().expect("tmp").keep()).expect("real");
    let (name, pubspec, main) = if (sdk.version.0, sdk.version.1) == (3, 12) {
        (
            "offload_lints",
            include_str!("testdata/offload_lints/pubspec.yaml"),
            include_str!("testdata/offload_lints/lib/main.dart"),
        )
    } else {
        (
            "settle_lints",
            include_str!("../sidecar/testdata/settle_lints/pubspec.yaml"),
            include_str!("../sidecar/testdata/settle_lints/lib/main.dart"),
        )
    };
    let plugin = base.join(name);
    let write = |path: &Path, text: &str| {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
        std::fs::write(path, text).expect("write");
    };
    write(&plugin.join("pubspec.yaml"), pubspec);
    write(&plugin.join("lib/main.dart"), main);
    let root = base.join("ws");
    write(
        &root.join("pubspec.yaml"),
        "name: ws\nenvironment:\n  sdk: ^3.9.0\n",
    );
    write(
        &root.join(".dart_tool/package_config.json"),
        r#"{"configVersion":2,"packages":[{"name":"ws","rootUri":"../","packageUri":"lib/","languageVersion":"3.9"}]}"#,
    );
    write(
        &root.join("analysis_options.yaml"),
        &format!(
            "plugins:\n  {name}:\n    path: ../{name}\n    diagnostics:\n      no_bools: true\n\nlinter:\n  rules:\n    - avoid_print\n"
        ),
    );
    write(
        &root.join("lib/a.dart"),
        "bool flag = true;\nint ten = 10;\n\nvoid main() {\n  print(flag);\n  print(ten);\n}\n",
    );
    write(
        &root.join("lib/b.dart"),
        "int other = 10;\nbool no = false;\n",
    );
    Some((dart, sdk, root))
}

/// One side of a session's stream: the client's writer, the server's
/// pushes kept per file, everything else in the inbox.
struct Client {
    to: Arc<Mutex<Box<dyn Write + Send>>>,
    inbox: Receiver<Value>,
    files: Arc<Mutex<BTreeMap<String, Value>>>,
    changed: Arc<Mutex<Instant>>,
    sent: u64,
    lsp: bool,
}

impl Client {
    fn start(from: impl Read + Send + 'static, to: impl Write + Send + 'static, lsp: bool) -> Self {
        let to: Arc<Mutex<Box<dyn Write + Send>>> = Arc::new(Mutex::new(Box::new(to)));
        let files = Arc::new(Mutex::new(BTreeMap::new()));
        let changed = Arc::new(Mutex::new(Instant::now()));
        let (send, inbox) = channel();
        {
            let (to, files, changed) = (Arc::clone(&to), Arc::clone(&files), Arc::clone(&changed));
            std::thread::spawn(move || {
                let mut reader = BufReader::new(from);
                loop {
                    let frame = if lsp {
                        super::lsp::read(&mut reader)
                    } else {
                        <Legacy as super::proxy::Wire>::read(&mut reader)
                    };
                    let Ok(Frame::Message(body)) = frame else {
                        return;
                    };
                    let Ok(message) = serde_json::from_slice::<Value>(&body) else {
                        continue;
                    };
                    let (file, list) = if lsp {
                        (&message["params"]["uri"], &message["params"]["diagnostics"])
                    } else {
                        (&message["params"]["file"], &message["params"]["errors"])
                    };
                    let push = if lsp {
                        message["method"] == "textDocument/publishDiagnostics"
                    } else {
                        message["event"] == "analysis.errors"
                    };
                    if push {
                        let file = file.as_str().expect("a file").to_owned();
                        let mut files = files.lock();
                        if list.as_array().is_some_and(Vec::is_empty) {
                            files.remove(&file);
                        } else {
                            files.insert(file, list.clone());
                        }
                        *changed.lock() = Instant::now();
                        continue;
                    }
                    if lsp
                        && let (Some(method), Some(id)) =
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
                        let mut to = to.lock();
                        super::lsp::write(&mut *to, reply.to_string().as_bytes()).expect("reply");
                        to.flush().expect("flush");
                        continue;
                    }
                    if send.send(message).is_err() {
                        return;
                    }
                }
            });
        }
        Self {
            to,
            inbox,
            files,
            changed,
            sent: 0,
            lsp,
        }
    }

    fn send(&self, message: &Value) {
        let mut to = self.to.lock();
        let body = message.to_string();
        if self.lsp {
            super::lsp::write(&mut *to, body.as_bytes()).expect("send");
        } else {
            to.write_all(body.as_bytes()).expect("send");
            to.write_all(b"\n").expect("send");
        }
        to.flush().expect("flush");
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.sent += 1;
        let id = if self.lsp {
            json!(self.sent)
        } else {
            json!(self.sent.to_string())
        };
        let mut message = json!({"id": id, "method": method, "params": params});
        if self.lsp {
            message["jsonrpc"] = json!("2.0");
        }
        self.send(&message);
        loop {
            let message = self.inbox.recv_timeout(SETTLE).expect("an answer");
            if message["id"] == id && message.get("method").is_none() {
                return message;
            }
        }
    }

    fn notify(&self, method: &str, params: Value) {
        self.send(&json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    /// The pushed lists once every plugin code shows and nothing moved
    /// for [`QUIET`].
    fn settled(&self) -> BTreeMap<String, Value> {
        let deadline = Instant::now() + SETTLE;
        loop {
            let files = self.files.lock().clone();
            let codes: Vec<String> = files
                .values()
                .flat_map(|list| list.as_array().cloned().unwrap_or_default())
                .filter_map(|row| row["code"].as_str().map(str::to_owned))
                .collect();
            let all = PLUGIN_CODES
                .iter()
                .all(|code| codes.iter().any(|seen| seen == code));
            if all && self.changed.lock().elapsed() > QUIET {
                return files;
            }
            assert!(Instant::now() < deadline, "never settled: {files:?}");
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    /// Waits until the pushed lists equal `expected`.
    fn reaches(&self, expected: &BTreeMap<String, Value>) {
        let deadline = Instant::now() + SETTLE;
        while *self.files.lock() != *expected || self.changed.lock().elapsed() < QUIET {
            assert!(
                Instant::now() < deadline,
                "never reached the stock lists: {:?}",
                self.files.lock()
            );
            std::thread::sleep(Duration::from_millis(250));
        }
    }
}

/// Two answers equal, or the first difference by JSON path.
fn same(ours: &Value, theirs: &Value, what: &str) {
    fn diff(ours: &Value, theirs: &Value, at: &str) -> Option<String> {
        match (ours, theirs) {
            (Value::Object(a), Value::Object(b)) => a.keys().chain(b.keys()).find_map(|key| {
                diff(
                    &a.get(key).cloned().unwrap_or(Value::Null),
                    &b.get(key).cloned().unwrap_or(Value::Null),
                    &format!("{at}.{key}"),
                )
            }),
            (Value::Array(a), Value::Array(b)) if a.len() == b.len() => a
                .iter()
                .zip(b)
                .enumerate()
                .find_map(|(index, (a, b))| diff(a, b, &format!("{at}[{index}]"))),
            _ if ours == theirs => None,
            _ => Some(format!("{at}: ours {ours} stock {theirs}")),
        }
    }
    if let Some(difference) = diff(ours, theirs, "") {
        panic!("{what} differs at {difference}");
    }
}

/// A child the test owns: killed and reaped however the test ends, so a
/// failed assertion never leaves a server running.
struct Reaped(std::process::Child);

impl Reaped {
    /// Waits for the child's own exit (after a shutdown request).
    fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        self.0.wait()
    }
}

impl Drop for Reaped {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The stock server on the client's other end.
fn stock(dart: &Path, args: &[&str], lsp: bool) -> (Client, Reaped) {
    let mut child = Command::new(dart)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("the stock server");
    let client = Client::start(
        child.stdout.take().expect("stdout"),
        child.stdin.take().expect("stdin"),
        lsp,
    );
    (client, Reaped(child))
}

/// The proxy on the client's other end.
fn proxied<W: super::proxy::Wire>(
    dart: &Path,
    args: &[&str],
    lsp: bool,
) -> (Client, std::thread::JoinHandle<u8>) {
    let (proxy_in, ide_out) = UnixStream::pair().expect("pair");
    let (ide_in, proxy_out) = UnixStream::pair().expect("pair");
    let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
    let dart = dart.to_path_buf();
    let proxy = std::thread::spawn(move || run_with::<W>(&dart, &args, proxy_in, proxy_out));
    (Client::start(ide_in, ide_out, lsp), proxy)
}

/// The plugin rows of the IDE's lists: `(file, row)` per row whose code
/// is a plugin's.
fn plugin_rows(files: &BTreeMap<String, Value>) -> Vec<(String, Value)> {
    files
        .iter()
        .flat_map(|(file, list)| {
            list.as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter(|row| PLUGIN_CODES.iter().any(|code| row["code"] == *code))
                .map(move |row| (file.clone(), row))
        })
        .collect()
}

/// `dart analyze --format=json` over `root`: `(file, offset, length,
/// severity, code, message)` per diagnostic, sorted and deduplicated (the
/// JSON face repeats a row per context that analyzed its file; dartq's
/// report, like the machine face, keeps one).
fn dart_analyze(dart: &Path, root: &Path) -> Vec<(String, u64, u64, String, String, String)> {
    let output = Command::new(dart)
        .args(["analyze", "--format=json", "."])
        .current_dir(root)
        .output()
        .expect("dart analyze");
    let text = String::from_utf8_lossy(&output.stdout);
    let json = text
        .lines()
        .find(|line| line.starts_with('{'))
        .expect("a JSON line");
    let value: Value = serde_json::from_str(json).expect("JSON");
    let mut rows: Vec<_> = value["diagnostics"]
        .as_array()
        .expect("diagnostics")
        .iter()
        .map(|row| {
            let start = &row["location"]["range"]["start"];
            let end = &row["location"]["range"]["end"];
            (
                row["location"]["file"].as_str().expect("file").to_owned(),
                start["offset"].as_u64().expect("offset"),
                end["offset"].as_u64().expect("offset") - start["offset"].as_u64().expect("offset"),
                row["severity"].as_str().expect("severity").to_owned(),
                row["code"].as_str().expect("code").to_owned(),
                row["problemMessage"].as_str().expect("message").to_owned(),
            )
        })
        .collect();
    rows.sort();
    rows.dedup();
    rows
}

fn report_rows(report: &crate::report::Report) -> Vec<(String, u64, u64, String, String, String)> {
    let mut rows: Vec<_> = report
        .rows
        .iter()
        .map(|row| {
            (
                row.location.file.to_string(),
                u64::from(row.location.offset),
                u64::from(row.location.length),
                row.severity.clone(),
                row.code.clone(),
                row.message.clone(),
            )
        })
        .collect();
    rows.sort();
    rows
}

/// The offloaded session's sidecar host, as `dartq ide status` shows it.
fn sidecar_pid(root: &Path) -> u32 {
    let deadline = Instant::now() + SETTLE;
    loop {
        for line in super::status() {
            let line: Value = serde_json::from_str(&line).expect("JSON");
            if line["folder"] == root.to_str().expect("UTF-8")
                && let Some(pid) = line["plugins"]["host"].as_u64()
            {
                return u32::try_from(pid).expect("a pid");
            }
        }
        assert!(Instant::now() < deadline, "no sidecar host");
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// The CLI's answer over the offloaded session equals `dart analyze`'s,
/// its plugin rows from the sidecar.
fn the_cli_answers_like_dart_analyze(dart: &Path, sdk: &Sdk, root: &Path, lsp: bool) {
    let aims = [Aim::Dir(root.to_path_buf())];
    if lsp {
        // The LSP rows rebuild through the version's seed table: nothing
        // learned.
        let _ = std::fs::remove_file(super::rows::codes_path(&sdk.version.to_string()));
    }
    let expected = dart_analyze(dart, root);
    assert!(
        expected.iter().any(|row| row.4 == "no_bools"),
        "{expected:?}"
    );
    let deadline = Instant::now() + SETTLE;
    let (report, plugins) = loop {
        match super::ask_with_plugins(root, &aims, sdk, super::ANSWER_TIMEOUT) {
            Err(reason) if Instant::now() < deadline && reason.contains("first analysis") => {
                std::thread::sleep(Duration::from_millis(500));
            }
            other => break other.expect("the IDE answers"),
        }
    };
    assert!(plugins, "ide+plugins");
    assert_eq!(report_rows(&report), expected);
}

fn initialize_lsp(client: &mut Client, root: &Path) {
    let uri = file_uri(root);
    client.request(
        "initialize",
        json!({"processId": std::process::id(), "rootUri": uri,
            "workspaceFolders": [{"uri": uri, "name": "ws"}],
            "capabilities": {
                "window": {"workDoneProgress": true},
                "workspace": {"configuration": true, "workspaceFolders": true, "applyEdit": true,
                    // `snippetEditSupport` is read from 3.13 on: there
                    // the standard snippet edits are compared, on 3.12
                    // the experimental ones.
                    "workspaceEdit": {"documentChanges": true,
                        "resourceOperations": ["create", "rename", "delete"],
                        "changeAnnotationSupport": {"groupsOnLabel": true},
                        "snippetEditSupport": true}},
                "textDocument": {
                    "publishDiagnostics": {"relatedInformation": true,
                        "codeDescriptionSupport": true, "tagSupport": {"valueSet": [1, 2]}},
                    "codeAction": {"codeActionLiteralSupport": {"codeActionKind": {"valueSet":
                        ["", "quickfix", "refactor", "refactor.extract", "refactor.inline",
                         "refactor.rewrite", "source", "source.organizeImports"]}},
                        "isPreferredSupport": true, "dataSupport": true}},
                "experimental": {"snippetTextEdit": true}},
            "initializationOptions": {}}),
    );
    client.notify("initialized", json!({}));
}

/// Every code action the IDE asks at the plugin rows of `a.dart`, as
/// answered — warmed once, so the stock plugin's first resolution does
/// not race its 500 ms.
fn code_actions(client: &mut Client, rows: &[(String, Value)]) -> Vec<Value> {
    let mut answers = Vec::new();
    for (uri, row) in rows {
        for only in [Value::Null, json!(["quickfix"]), json!(["refactor"])] {
            let mut context = json!({"diagnostics": [row], "triggerKind": 1});
            if !only.is_null() {
                context["only"] = only.clone();
            }
            let params =
                json!({"textDocument": {"uri": uri}, "range": row["range"], "context": context});
            let _ = client.request("textDocument/codeAction", params.clone());
            answers.push(client.request("textDocument/codeAction", params)["result"].clone());
        }
    }
    answers
}

#[test]
#[ignore = "drives Dart 3.12 or 3.13 language servers with a real plugin; see the module docs"]
fn lsp_offload_matches_the_stock_server() {
    let Some((dart, sdk, root)) = fixture() else {
        return;
    };
    let a = root.join("lib/a.dart");
    let text = std::fs::read_to_string(&a).expect("a.dart");
    let open = |client: &Client| {
        client.notify(
            "textDocument/didOpen",
            json!({"textDocument": {"uri": file_uri(&a), "languageId": "dart", "version": 1, "text": text}}),
        );
    };
    let args = ["language-server", "--protocol=lsp", "--client-id=test"];

    let (mut stock_client, mut child) = stock(&dart, &args, true);
    initialize_lsp(&mut stock_client, &root);
    open(&stock_client);
    let expected = stock_client.settled();
    let rows = plugin_rows(&expected);
    assert!(rows.len() >= 3, "{expected:?}");
    let stock_actions = code_actions(&mut stock_client, &rows);
    stock_client.request("shutdown", Value::Null);
    stock_client.notify("exit", Value::Null);
    let _ = child.wait();

    let started = Instant::now();
    let (mut client, proxy) = proxied::<Lsp>(&dart, &["--lsp", "--client-id=test"], true);
    initialize_lsp(&mut client, &root);
    open(&client);
    let offloaded = client.settled();
    eprintln!("offloaded LSP session settled in {:?}", started.elapsed());
    assert_eq!(offloaded, expected, "the IDE's diagnostics");
    let actions = code_actions(&mut client, &plugin_rows(&offloaded));
    assert_eq!(actions.len(), stock_actions.len());
    for (ours, theirs) in actions.iter().zip(&stock_actions) {
        same(ours, theirs, "a code action answer");
    }
    assert!(
        actions
            .iter()
            .flat_map(|list| list.as_array().cloned().unwrap_or_default())
            .any(|action| action["command"]["arguments"][0]["action"] == "fix from plugin"),
        "plugin fixes were compared"
    );
    let snippet = if (sdk.version.0, sdk.version.1) == (3, 12) {
        "insertTextFormat"
    } else {
        "snippet"
    };
    assert!(
        actions
            .iter()
            .flat_map(|list| list.as_array().cloned().unwrap_or_default())
            .any(|action| action["edit"]["documentChanges"][0]["edits"][0]
                .get(snippet)
                .is_some()),
        "a plugin snippet edit ({snippet}) was compared"
    );
    the_cli_answers_like_dart_analyze(&dart, &sdk, &root, true);

    // A dead sidecar: the server runs the plugin again.
    let pid = sidecar_pid(&root);
    eprintln!(
        "sidecar host RSS {} MiB; test process tree (proxy, server, host) RSS {} MiB",
        dartq_toolchain::proc::tree_rss_bytes(pid) >> 20,
        dartq_toolchain::proc::tree_rss_bytes(std::process::id()) >> 20
    );
    // SAFETY: a plain kill of the host this session spawned.
    unsafe { libc::kill(i32::try_from(pid).expect("a pid"), libc::SIGKILL) };
    client.reaches(&expected);
    let refused = super::ask(&root, &[Aim::Dir(root.clone())], &sdk).expect_err("refused");
    assert!(refused.contains("plugin sidecar stopped"), "{refused}");

    client.request("shutdown", Value::Null);
    client.notify("exit", Value::Null);
    let _ = client.to.lock().flush();
    drop(client);
    let _ = proxy.join();
}

fn initialize_legacy(client: &mut Client, root: &Path) {
    client.request("server.getVersion", json!({}));
    client.request(
        "server.setSubscriptions",
        json!({"subscriptions": ["STATUS"]}),
    );
    client.request(
        "server.setClientCapabilities",
        json!({"requests": ["openUrlRequest", "showMessageRequest"], "supportsUris": true}),
    );
    client.request(
        "analysis.setAnalysisRoots",
        json!({"included": [file_uri(root)], "excluded": [file_uri(&root.join(".idea"))]}),
    );
    client.request(
        "analysis.setPriorityFiles",
        json!({"files": [file_uri(&root.join("lib/a.dart"))]}),
    );
}

/// Every fix and assist answer at the plugin rows, warmed once.
fn edits(client: &mut Client, rows: &[(String, Value)]) -> Vec<Value> {
    let mut answers = Vec::new();
    for (file, row) in rows {
        let offset = &row["location"]["offset"];
        let length = &row["location"]["length"];
        for (method, params) in [
            ("edit.getFixes", json!({"file": file, "offset": offset})),
            (
                "edit.getAssists",
                json!({"file": file, "offset": offset, "length": length}),
            ),
        ] {
            let _ = client.request(method, params.clone());
            answers.push(client.request(method, params)["result"].clone());
        }
    }
    answers
}

#[test]
#[ignore = "drives Dart 3.12 or 3.13 analysis servers with a real plugin; see the module docs"]
fn legacy_offload_matches_the_stock_server() {
    let Some((dart, sdk, root)) = fixture() else {
        return;
    };
    let args = [
        "language-server",
        "--client-id=IntelliJ-IDEA",
        "--client-version=2025.1",
        "--protocol=analyzer",
        "--suppress-analytics",
    ];
    let (mut stock_client, mut child) = stock(&dart, &args, false);
    initialize_legacy(&mut stock_client, &root);
    let expected = stock_client.settled();
    let rows = plugin_rows(&expected);
    assert!(rows.len() >= 3, "{expected:?}");
    let stock_edits = edits(&mut stock_client, &rows);
    stock_client.request("server.shutdown", json!({}));
    let _ = child.wait();

    let started = Instant::now();
    let (mut client, proxy) = proxied::<Legacy>(&dart, &args, false);
    initialize_legacy(&mut client, &root);
    let offloaded = client.settled();
    eprintln!(
        "offloaded legacy session settled in {:?}",
        started.elapsed()
    );
    assert_eq!(offloaded, expected, "the IDE's diagnostics");
    let answers = edits(&mut client, &plugin_rows(&offloaded));
    for (ours, theirs) in answers.iter().zip(&stock_edits) {
        same(ours, theirs, "fixes and assists");
    }
    assert_eq!(answers.len(), stock_edits.len());
    assert!(
        answers.iter().any(
            |answer| answer["fixes"]
                .as_array()
                .is_some_and(|fixes| fixes.iter().any(|fix| PLUGIN_CODES
                    .iter()
                    .any(|code| fix["error"]["code"] == *code)))
        ),
        "plugin fixes were compared"
    );
    the_cli_answers_like_dart_analyze(&dart, &sdk, &root, false);

    let pid = sidecar_pid(&root);
    // SAFETY: a plain kill of the host this session spawned.
    unsafe { libc::kill(i32::try_from(pid).expect("a pid"), libc::SIGKILL) };
    client.reaches(&expected);
    let refused = super::ask(&root, &[Aim::Dir(root.clone())], &sdk).expect_err("refused");
    assert!(refused.contains("plugin sidecar stopped"), "{refused}");

    client.request("server.shutdown", json!({}));
    assert_eq!(proxy.join().expect("the proxy"), 0);
}
