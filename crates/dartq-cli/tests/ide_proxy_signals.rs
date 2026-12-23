//! `dartq ide proxy` killed the way IDEs end it — SIGTERM (VS Code's
//! dispose) and SIGKILL (the `JetBrains` destroy) to the proxy's own pid —
//! takes the stock analysis server and the plugin sidecar's host with it
//! (the guard reaps what the proxy watched).
//!
//! Run with `XDG_CACHE_HOME` set to a scratch directory, a Dart 3.11, 3.12
//! or 3.13 `dart` on `PATH`, and the sidecar line's plugin dependencies in
//! the pub cache: `analysis_server_plugin` 0.3.14, `analyzer` 12.1.0 and
//! `analyzer_plugin` 0.14.8 (3.12); 0.3.26, 14.7.0 and 0.14.20 (3.13). On
//! 3.11, which has no sidecar, the workspace configures no plugin and the
//! proxy takes its server alone along.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
    std::fs::write(path, text).expect("write");
}

/// The `PATH` dart's minor line: `(3, 13)` for `Dart SDK version: 3.13.7`.
fn dart_line() -> (u32, u32) {
    let out = Command::new("dart")
        .arg("--version")
        .output()
        .expect("dart");
    let text =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    let version = text
        .split_whitespace()
        .find(|word| word.starts_with("3."))
        .expect("a version");
    let mut parts = version
        .split('.')
        .map(|part| part.parse().expect("a number"));
    (parts.next().expect("major"), parts.next().expect("minor"))
}

/// Whether the `PATH` dart's line runs the plugin sidecar.
fn sidecar_line() -> bool {
    matches!(dart_line(), (3, 12 | 13))
}

/// A workspace whose path plugin the sidecar admits: the 3.12 offload
/// fixture, or the 0.3.26 one on 3.13; on a line without the sidecar, one
/// with no plugin.
fn workspace() -> PathBuf {
    let base = std::fs::canonicalize(tempfile::tempdir().expect("tmp").keep()).expect("real");
    let (name, dir) = if dart_line() == (3, 12) {
        ("offload_lints", "ide/testdata/offload_lints")
    } else {
        ("settle_lints", "sidecar/testdata/settle_lints")
    };
    let plugin = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../dartq-analyzer-host/src")
        .join(dir);
    for file in ["pubspec.yaml", "lib/main.dart"] {
        write(
            &base.join(name).join(file),
            &std::fs::read_to_string(plugin.join(file)).expect("fixture"),
        );
    }
    let root = base.join("ws");
    write(
        &root.join("pubspec.yaml"),
        "name: ws\nenvironment:\n  sdk: ^3.9.0\n",
    );
    write(
        &root.join(".dart_tool/package_config.json"),
        r#"{"configVersion":2,"packages":[{"name":"ws","rootUri":"../","packageUri":"lib/","languageVersion":"3.9"}]}"#,
    );
    if sidecar_line() {
        write(
            &root.join("analysis_options.yaml"),
            &format!(
                "plugins:\n  {name}:\n    path: ../{name}\n    diagnostics:\n      no_bools: true\n"
            ),
        );
    }
    write(&root.join("lib/a.dart"), "bool flag = true;\n");
    root
}

fn frame(body: &str) -> Vec<u8> {
    format!("Content-Length: {}\r\n\r\n{body}", body.len()).into_bytes()
}

/// The pids whose parent is `pid`.
fn children(pid: u32) -> Vec<u32> {
    let out = Command::new("pgrep")
        .args(["-P", &pid.to_string()])
        .output()
        .expect("pgrep");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| line.trim().parse().ok())
        .collect()
}

fn alive(pid: u32) -> bool {
    // SAFETY: signal 0 only probes.
    unsafe { libc::kill(pid.cast_signed(), 0) == 0 }
}

fn command(pid: u32) -> String {
    let out = Command::new("ps")
        .args(["-o", "command=", "-p", &pid.to_string()])
        .output()
        .expect("ps");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// The `PATH` dart.
fn path_dart() -> String {
    let out = Command::new("sh")
        .args(["-c", "command -v dart"])
        .output()
        .expect("dart");
    String::from_utf8(out.stdout).expect("UTF-8")
}

/// The proxy over `root`, once its server — and on a sidecar line its
/// sidecar host — run.
#[allow(clippy::zombie_processes, reason = "the caller signals and waits")]
fn started(root: &Path) -> (Child, Vec<u32>) {
    let dart = path_dart();
    let mut proxy = Command::new(env!("CARGO_BIN_EXE_dartq"))
        .args([
            "ide",
            "proxy",
            "--contract",
            "1",
            "--dart",
            dart.trim(),
            "--",
        ])
        .args(["--lsp", "--client-id=test"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("the proxy");
    let mut stdin = proxy.stdin.take().expect("stdin");
    let mut stdout = BufReader::new(proxy.stdout.take().expect("stdout"));
    let uri = format!("file://{}", root.display());
    let initialize = format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"processId":null,"rootUri":"{uri}","workspaceFolders":[{{"uri":"{uri}","name":"ws"}}],"capabilities":{{"window":{{"workDoneProgress":true}},"workspace":{{"configuration":true}}}}}}}}"#
    );
    stdin.write_all(&frame(&initialize)).expect("initialize");
    stdin
        .write_all(&frame(
            r#"{"jsonrpc":"2.0","method":"initialized","params":{}}"#,
        ))
        .expect("initialized");
    // Answer the server's requests (configuration, progress) with
    // nothing, forever, so it proceeds.
    std::thread::spawn(move || {
        let mut header = String::new();
        loop {
            header.clear();
            let mut length = 0;
            loop {
                header.clear();
                if stdout.read_line(&mut header).unwrap_or(0) == 0 {
                    return;
                }
                if header == "\r\n" {
                    break;
                }
                if let Some(value) = header.strip_prefix("Content-Length: ") {
                    length = value.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0; length];
            if stdout.read_exact(&mut body).is_err() {
                return;
            }
            let text = String::from_utf8_lossy(&body);
            if text.contains("\"workspace/configuration\"")
                || text.contains("\"window/workDoneProgress/create\"")
            {
                let id = text
                    .split("\"id\":")
                    .nth(1)
                    .and_then(|rest| rest.split([',', '}']).next())
                    .unwrap_or("0")
                    .to_owned();
                let result = if text.contains("configuration") {
                    "[{},{}]"
                } else {
                    "null"
                };
                let reply = format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{result}}}"#);
                if stdin.write_all(&frame(&reply)).is_err() {
                    return;
                }
            }
        }
    });
    let sidecar = sidecar_line();
    let deadline = Instant::now() + Duration::from_mins(10);
    loop {
        let kids = children(proxy.id());
        let host = kids
            .iter()
            .copied()
            .find(|pid| command(*pid).contains("plugin-host"));
        let server = kids
            .iter()
            .copied()
            .find(|pid| command(*pid).contains("language-server"));
        if let Some(server) = server
            && (host.is_some() || !sidecar)
        {
            return (proxy, std::iter::once(server).chain(host).collect());
        }
        assert!(
            Instant::now() < deadline,
            "no server and sidecar host under the proxy"
        );
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn reaped(pids: &[u32]) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while pids.iter().any(|pid| alive(*pid)) {
        assert!(Instant::now() < deadline, "left running: {pids:?}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
#[ignore = "drives a Dart 3.11, 3.12 or 3.13 language server and a plugin sidecar; see the file docs"]
fn a_signalled_proxy_takes_its_server_and_sidecar_along() {
    assert!(
        std::env::var_os("XDG_CACHE_HOME").is_some(),
        "run with XDG_CACHE_HOME set to a scratch directory"
    );
    let root = workspace();
    for signal in [libc::SIGTERM, libc::SIGKILL] {
        let (mut proxy, pids) = started(&root);
        // SAFETY: a plain kill of the child this test spawned.
        unsafe { libc::kill(proxy.id().cast_signed(), signal) };
        let _ = proxy.wait();
        reaped(&pids);
    }
}
