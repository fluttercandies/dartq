//! The `dartq debug` shell: the debug face's CLI verb group — a thin
//! proxy to the worktree's resident session over the same daemon-call
//! transport the MCP server uses ([`crate::mcp`]). One engine, one
//! protocol: every subcommand maps to exactly one `dartq/debug/*`
//! daemon method with the daemon's own `snake_case` parameter spellings
//! (`--ws-uri`, `--dart-defines`, …), so the CLI and MCP faces are
//! interchangeable — whatever one can drive, the other can too.
//!
//! Output contract: the format axis on every subcommand (`--format
//! lon|json|text`, `lon` the default — the daemon's answer as one
//! canonical line; `json` the answer verbatim; `text` the indented
//! `status` listing, every other face a write-ish
//! operation whose record rides the lon spelling). Exit tiers: 0 the
//! answer rode stdout; 1 the daemon answered a domain error (one
//! `{"error":{"code","msg"}}` line on stdout — the debug family's
//! `DARTQ/DEBUG/*` machine-code prefix rides the message); 64 usage
//! (clap or an unresolvable worktree); 4 the proxy never got an answer
//! (no resident session, transport, wedge).

#![allow(clippy::semicolon_if_nothing_returned)]
use std::path::{Path, PathBuf};

use clap::{Args, Subcommand, ValueEnum};
use serde_json::{Value, json};

use crate::exit;
use crate::mcp::{Mcp, ProxyError, daemon_call};

/// `dartq debug` — drive debug sessions on the resident engine.
#[derive(Args)]
pub struct DebugArgs {
    #[command(subcommand)]
    command: DebugCommand,
}

#[derive(Subcommand)]
enum DebugCommand {
    /// Launch a debug session for a Dart script or a Flutter app (the
    /// primary target). The app pauses at start — the takeover window:
    /// arm breakpoints with `breakpoint add`, then `resume`. Not for:
    /// debugging an already-running program (`attach`).
    Launch(LaunchArgs),
    /// Attach a debug session to a running VM service ws URI —
    /// including one owned by a live `flutter run` (dartq speaks only
    /// the service protocol; the tool's own console keeps working).
    /// Not for: starting fresh (`launch`).
    Attach(AttachArgs),
    /// Detach one debug session; the program keeps running and the
    /// answer carries the ws URI for re-attaching later. Not for:
    /// terminating it (`stop`).
    Detach(SessionArgs),
    /// Stop one debug session and its launched program (a Flutter app
    /// is shut down through the tool's own cleanup ladder — no
    /// orphaned app). Not for: keeping it running (`detach`).
    Stop(SessionArgs),
    /// The worktree's debug sessions and their stopped states —
    /// orientation after a stop event. With `-s/--session`, one
    /// session's detail including its breakpoints. The answer is always
    /// a document — `v`, `sessions`, `orphans` (the re-attach trail of
    /// sessions a daemon released on its way out, #2619) — even when
    /// both arrays are empty: a machine face never prints nothing.
    Status(StatusArgs),
    /// A stopped frame snapshot of one isolate: why it stopped, where,
    /// the stack summary, and the top frame's variables with
    /// lazy-expansion handles. Not for: the program's output (`output`).
    Snapshot(SnapshotArgs),
    /// Evaluate one Dart expression in a paused frame (`--frame-index`)
    /// or the isolate's root library. Use for: inspecting state the
    /// snapshot only names; verifying a fix from inside the app.
    Evaluate(EvaluateArgs),
    /// Step a paused session: into / over / out. Not for: free-running
    /// (`resume`).
    Step(StepArgs),
    /// Interrupt a running session to inspect state. Not for: stepping
    /// (that rides `step` after the pause) or resuming (`resume`).
    Pause(FlowArgs),
    /// Resume a paused session. Use for: continuing after any stop.
    /// Not for: stepping (`step`).
    Resume(FlowArgs),
    /// Add or remove breakpoints.
    Breakpoint(BreakpointArgs),
    /// Set a session's exception pause mode: none / uncaught / all.
    /// Use for: breaking on throws. Not for: line stops
    /// (`breakpoint add`).
    #[command(name = "exception-pause")]
    ExceptionPause(ExceptionPauseArgs),
    /// Hot reload (`reloadSources`): on a Flutter session this is the
    /// tool's own orchestrated reload (source push + reassemble), so
    /// edits on disk take effect. A broken edit answers the compile
    /// error as data; the session stays usable. Not for: state resets
    /// (`restart`).
    Reload(ReloadArgs),
    /// Hot restart (Flutter): state resets like the tool's `R`,
    /// isolates are rebuilt, and the session re-arms its breakpoints on
    /// the new isolate (the answer lists them). Not for: keeping state
    /// (`reload`).
    Restart(SessionArgs),
    /// Cursor-paged debugger events of one session. Use for: replaying
    /// what the debugger did. Not for: program stdout (`output`).
    Events(EventsArgs),
    /// Cursor-paged program output of one session. Use for: reading
    /// what the program printed. Not for: debugger lifecycle (`events`).
    Output(OutputArgs),
}

/// The worktree every subcommand binds to — flattened into each, with
/// the shared format axis.
#[derive(Args)]
struct WorktreeArgs {
    /// The worktree whose resident session drives the debug face;
    /// defaults to the current directory.
    #[arg(long, default_value = ".")]
    dir: PathBuf,
    /// Dart SDK root; defaults to `$DART_SDK`.
    #[arg(long)]
    sdk: Option<PathBuf>,
    /// Output format: `lon` (the default), `json`, or `text` (the
    /// indented `status` listing; the other faces ride the lon record —
    /// a write's output is a record, not prose).
    #[arg(long, value_enum, default_value_t = crate::OutputFormat::Lon)]
    format: crate::OutputFormat,
}

#[derive(Args)]
struct LaunchArgs {
    /// The entrypoint to run: a Dart script (`dart <script>`) or a
    /// Flutter target (`flutter run -t <script>`); relative resolves
    /// against the working directory, or against the worktree root when it
    /// names no file there.
    script: PathBuf,
    /// Which toolchain launches.
    #[arg(long, value_enum, default_value_t = LaunchKindArg::Dart)]
    kind: LaunchKindArg,
    /// Arguments passed to the program after the script; everything
    /// after `--` rides along verbatim.
    #[arg(trailing_var_arg = true, allow_hyphen_values = true, num_args = 0..)]
    args: Vec<String>,
    /// VM flags ahead of the script (Dart launches only — a Flutter
    /// launch rejects them; pass tool flags through `--flutterArgs`).
    #[arg(long = "vm-flags", value_name = "FLAG", allow_hyphen_values = true)]
    vm_flags: Vec<String>,
    /// Release the start pause: the program runs immediately. The
    /// default pauses at start — the takeover window for arming
    /// breakpoints. `--pause-on-start` restores it.
    #[arg(long = "no-pause-on-start", overrides_with = "pause_on_start")]
    no_pause_on_start: bool,
    /// The positive spelling — see `no_pause_on_start`.
    #[arg(
        long = "pause-on-start",
        hide = true,
        overrides_with = "no_pause_on_start"
    )]
    pause_on_start: bool,
    /// Working directory for the launched program; relative resolves
    /// against the worktree root.
    #[arg(long)]
    cwd: Option<PathBuf>,
    /// Flutter: the device id (`flutter run -d`).
    #[arg(long, value_name = "ID")]
    device: Option<String>,
    /// Flutter: the build flavor (`flutter run --flavor`).
    #[arg(long)]
    flavor: Option<String>,
    /// Flutter: `--dart-define` entries, `KEY=VALUE`; repeatable.
    #[arg(long = "dart-defines", value_name = "KEY=VALUE")]
    dart_defines: Vec<String>,
    /// Flutter: extra `flutter run` arguments passed through verbatim;
    /// repeatable.
    #[arg(long = "flutter-args", value_name = "FLAG", allow_hyphen_values = true)]
    flutter_args: Vec<String>,
    #[command(flatten)]
    worktree: WorktreeArgs,
}

#[derive(Args)]
struct AttachArgs {
    /// The VM service WebSocket URI to attach to.
    #[arg(long = "ws-uri", value_name = "WS_URI")]
    ws_uri: String,
    #[command(flatten)]
    worktree: WorktreeArgs,
}

/// The session selector every driving verb carries: `-s/--session ID`
/// names one; absent drives the sole live session (zero live or several
/// live answer a machine-coded `DARTQ/DEBUG/*` error — the several case
/// lists every candidate).
#[derive(Args)]
struct SessionArgs {
    /// The debug session to drive; absent drives the sole live session.
    #[arg(short = 's', long = "session", value_name = "ID")]
    session: Option<u32>,
    #[command(flatten)]
    worktree: WorktreeArgs,
}

/// The selector-only faces (`detach` / `stop` / `restart`) share
/// [`SessionArgs`] verbatim.

#[derive(Args)]
struct StatusArgs {
    /// One session's detail (with its breakpoints); absent lists every
    /// debug session of the worktree's resident engine.
    #[arg(short = 's', long = "session", value_name = "ID")]
    session: Option<u32>,
    #[command(flatten)]
    worktree: WorktreeArgs,
}

#[derive(Args)]
struct SnapshotArgs {
    /// The debug session to read; absent drives the sole live session.
    #[arg(short = 's', long = "session", value_name = "ID")]
    session: Option<u32>,
    /// The isolate to read (`launch`'s `isolateIds`, or `status`).
    #[arg(long)]
    isolate: String,
    #[command(flatten)]
    worktree: WorktreeArgs,
}

#[derive(Args)]
struct EvaluateArgs {
    /// The debug session to evaluate in; absent drives the sole live
    /// session.
    #[arg(short = 's', long = "session", value_name = "ID")]
    session: Option<u32>,
    /// The Dart expression to evaluate.
    expression: String,
    /// Evaluate in this frame of the paused isolate; absent evaluates
    /// in the isolate's root library.
    #[arg(long = "frame-index")]
    frame_index: Option<u32>,
    #[arg(long)]
    isolate: Option<String>,
    #[command(flatten)]
    worktree: WorktreeArgs,
}

#[derive(Args)]
struct StepArgs {
    /// The debug session to step; absent drives the sole live session.
    #[arg(short = 's', long = "session", value_name = "ID")]
    session: Option<u32>,
    /// How to step.
    option: StepOptionArg,
    #[arg(long)]
    isolate: Option<String>,
    #[command(flatten)]
    worktree: WorktreeArgs,
}

/// The `pause` / `resume` faces: the selector plus an optional isolate.
#[derive(Args)]
struct FlowArgs {
    /// The debug session to drive; absent drives the sole live session.
    #[arg(short = 's', long = "session", value_name = "ID")]
    session: Option<u32>,
    #[arg(long)]
    isolate: Option<String>,
    #[command(flatten)]
    worktree: WorktreeArgs,
}

#[derive(Args)]
struct BreakpointArgs {
    #[command(subcommand)]
    command: BreakpointCommand,
}

#[derive(Subcommand)]
enum BreakpointCommand {
    /// Arm a line breakpoint (`--script` with `--line`, optional
    /// `--column`) or a function-entry breakpoint (`--functionId`);
    /// `--condition` makes it conditional. Not for: exception stops
    /// (`exception-pause`).
    Add(BreakpointAddArgs),
    /// Remove one breakpoint by id (`breakpoint add`'s answer, or
    /// `status`). Not for: resuming (`resume`).
    #[command(name = "rm")]
    Remove(BreakpointRemoveArgs),
}

#[derive(Args)]
struct BreakpointAddArgs {
    /// The debug session to arm on; absent drives the sole live
    /// session.
    #[arg(short = 's', long = "session", value_name = "ID")]
    session: Option<u32>,
    /// The script URI of the line to break on
    /// (`package:app/main.dart`); pair with `--line`.
    #[arg(long, requires = "line")]
    script: Option<String>,
    /// The 1-based line to break on; pair with `--script`.
    #[arg(long, requires = "script")]
    line: Option<u32>,
    /// Column narrowing within the line.
    #[arg(long, requires = "line")]
    column: Option<u32>,
    /// A function entry to break on (`functions/42`) — the alternative
    /// to the `--script`/`--line` pair.
    #[arg(long = "function-id", value_name = "ID", conflicts_with_all = ["script", "line"])]
    function_id: Option<String>,
    /// A Dart condition; the breakpoint fires only when it evaluates
    /// true.
    #[arg(long)]
    condition: Option<String>,
    #[arg(long)]
    isolate: Option<String>,
    #[command(flatten)]
    worktree: WorktreeArgs,
}

#[derive(Args)]
struct BreakpointRemoveArgs {
    /// The debug session to clear on; absent drives the sole live
    /// session.
    #[arg(short = 's', long = "session", value_name = "ID")]
    session: Option<u32>,
    /// The breakpoint id to remove.
    #[arg(long = "breakpoint-id", value_name = "ID")]
    breakpoint_id: String,
    #[arg(long)]
    isolate: Option<String>,
    #[command(flatten)]
    worktree: WorktreeArgs,
}

#[derive(Args)]
struct ExceptionPauseArgs {
    /// The debug session to set; absent drives the sole live session.
    #[arg(short = 's', long = "session", value_name = "ID")]
    session: Option<u32>,
    /// When to pause on exceptions.
    mode: PauseModeArg,
    #[arg(long)]
    isolate: Option<String>,
    #[command(flatten)]
    worktree: WorktreeArgs,
}

#[derive(Args)]
struct ReloadArgs {
    /// The debug session to reload; absent drives the sole live
    /// session.
    #[arg(short = 's', long = "session", value_name = "ID")]
    session: Option<u32>,
    #[arg(long)]
    isolate: Option<String>,
    /// Force the reload past the VM's viability check.
    #[arg(long)]
    force: bool,
    #[command(flatten)]
    worktree: WorktreeArgs,
}

#[derive(Args)]
struct EventsArgs {
    /// The debug session to read; absent drives the sole live session.
    #[arg(short = 's', long = "session", value_name = "ID")]
    session: Option<u32>,
    /// The cursor: events after this position (the last page's
    /// `nextCursor`); absent reads from the head.
    #[arg(long)]
    since: Option<u64>,
    /// At most this many events per page.
    #[arg(long, default_value_t = 64)]
    limit: usize,
    #[command(flatten)]
    worktree: WorktreeArgs,
}

#[derive(Args)]
struct OutputArgs {
    /// The debug session to read; absent drives the sole live session.
    #[arg(short = 's', long = "session", value_name = "ID")]
    session: Option<u32>,
    /// Which stream to read.
    #[arg(long, value_enum, default_value_t = StreamArg::Stdout)]
    stream: StreamArg,
    /// The cursor: output after this byte position (the last page's
    /// `nextCursor`); absent reads from the head.
    #[arg(long)]
    since: Option<u64>,
    /// At most this many bytes per page.
    #[arg(long = "max-bytes", default_value_t = 4096)]
    max_bytes: usize,
    #[command(flatten)]
    worktree: WorktreeArgs,
}

// The enum-spelled selectors — the daemon's wire words, exactly.

/// Which toolchain a launch drives.
#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum LaunchKindArg {
    /// `dart <script>`.
    Dart,
    /// `flutter run -t <script>` — the primary target platform.
    Flutter,
}

impl LaunchKindArg {
    fn wire(self) -> &'static str {
        match self {
            Self::Dart => "dart",
            Self::Flutter => "flutter",
        }
    }
}

/// How to step.
#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum StepOptionArg {
    /// Into the callee.
    Into,
    /// Over the callee.
    Over,
    /// Out of the current frame.
    Out,
}

impl StepOptionArg {
    fn wire(self) -> &'static str {
        match self {
            Self::Into => "into",
            Self::Over => "over",
            Self::Out => "out",
        }
    }
}

/// When to pause on exceptions.
#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum PauseModeArg {
    #[value(name = "none")]
    None,
    /// Pause only on uncaught throws.
    #[value(name = "uncaught")]
    Uncaught,
    /// Pause on every throw.
    #[value(name = "all")]
    All,
}

impl PauseModeArg {
    fn wire(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Uncaught => "uncaught",
            Self::All => "all",
        }
    }
}

/// Which program stream to read.
#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum StreamArg {
    /// The program's stdout.
    Stdout,
    /// The program's stderr.
    Stderr,
}

impl StreamArg {
    fn wire(self) -> &'static str {
        match self {
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
        }
    }
}

// ---------------------------------------------------------------------------
// The proxy mapping
// ---------------------------------------------------------------------------

/// One parsed subcommand's proxy target: the worktree the session binds
/// to, the output format, plus the daemon method and its parameters.
struct Request<'a> {
    dir: &'a Path,
    sdk: Option<&'a Path>,
    format: crate::OutputFormat,
    method: &'static str,
    params: Value,
}

impl DebugArgs {
    /// The proxy mapping — every subcommand to its `dartq/debug/*`
    /// method and the daemon's own parameter spellings. Pure: no I/O,
    /// no session, unit-testable in isolation.
    fn request(&self) -> Request<'_> {
        let (worktree, method, params) = match &self.command {
            DebugCommand::Launch(args) => {
                let mut params = json!({
                    "script": &args.script,
                    "kind": args.kind.wire(),
                    "args": &args.args,
                    "vm_flags": &args.vm_flags,
                    "dart_defines": &args.dart_defines,
                    "flutter_args": &args.flutter_args,
                });
                // The daemon's default is pause-on-start; only the
                // explicit opt-out rides the wire.
                if args.no_pause_on_start {
                    params["pause_on_start"] = json!(false);
                }
                if let Some(cwd) = &args.cwd {
                    params["cwd"] = json!(cwd);
                }
                if let Some(device) = &args.device {
                    params["device"] = json!(device);
                }
                if let Some(flavor) = &args.flavor {
                    params["flavor"] = json!(flavor);
                }
                (&args.worktree, "dartq/debug/launch", params)
            }
            DebugCommand::Attach(args) => (
                &args.worktree,
                "dartq/debug/attach",
                json!({"ws_uri": &args.ws_uri}),
            ),
            DebugCommand::Detach(args) => (
                &args.worktree,
                "dartq/debug/detach",
                json!({"session_id": args.session}),
            ),
            DebugCommand::Stop(args) => (
                &args.worktree,
                "dartq/debug/stop",
                json!({"session_id": args.session}),
            ),
            DebugCommand::Status(args) => {
                let mut params = json!({});
                if let Some(id) = args.session {
                    params["session_id"] = json!(id);
                }
                (&args.worktree, "dartq/debug/status", params)
            }
            DebugCommand::Snapshot(args) => (
                &args.worktree,
                "dartq/debug/snapshot",
                json!({"session_id": args.session, "isolate": &args.isolate}),
            ),
            DebugCommand::Evaluate(args) => {
                let mut params = json!({
                    "session_id": args.session,
                    "expression": &args.expression,
                });
                if let Some(frame) = args.frame_index {
                    params["frame_index"] = json!(frame);
                }
                if let Some(isolate) = &args.isolate {
                    params["isolate"] = json!(isolate);
                }
                (&args.worktree, "dartq/debug/evaluate", params)
            }
            DebugCommand::Step(args) => {
                let mut params = json!({
                    "session_id": args.session,
                    "option": args.option.wire(),
                });
                if let Some(isolate) = &args.isolate {
                    params["isolate"] = json!(isolate);
                }
                (&args.worktree, "dartq/debug/step", params)
            }
            DebugCommand::Pause(args) => {
                let mut params = json!({"session_id": args.session});
                if let Some(isolate) = &args.isolate {
                    params["isolate"] = json!(isolate);
                }
                (&args.worktree, "dartq/debug/pause", params)
            }
            DebugCommand::Resume(args) => {
                let mut params = json!({"session_id": args.session});
                if let Some(isolate) = &args.isolate {
                    params["isolate"] = json!(isolate);
                }
                (&args.worktree, "dartq/debug/resume", params)
            }
            DebugCommand::Breakpoint(breakpoint) => match &breakpoint.command {
                BreakpointCommand::Add(args) => {
                    let mut location = json!({});
                    if let (Some(script), line) = (&args.script, args.line) {
                        location["script"] = json!(script);
                        location["line"] = json!(line);
                        if let Some(column) = args.column {
                            location["column"] = json!(column);
                        }
                    } else if let Some(function) = &args.function_id {
                        location["function_id"] = json!(function);
                    }
                    let mut params = json!({
                        "session_id": args.session,
                        "location": location,
                    });
                    if let Some(condition) = &args.condition {
                        params["condition"] = json!(condition);
                    }
                    if let Some(isolate) = &args.isolate {
                        params["isolate"] = json!(isolate);
                    }
                    (&args.worktree, "dartq/debug/breakpointAdd", params)
                }
                BreakpointCommand::Remove(args) => {
                    let mut params = json!({
                        "session_id": args.session,
                        "breakpoint_id": &args.breakpoint_id,
                    });
                    if let Some(isolate) = &args.isolate {
                        params["isolate"] = json!(isolate);
                    }
                    (&args.worktree, "dartq/debug/breakpointRemove", params)
                }
            },
            DebugCommand::ExceptionPause(args) => {
                let mut params = json!({
                    "session_id": args.session,
                    "mode": args.mode.wire(),
                });
                if let Some(isolate) = &args.isolate {
                    params["isolate"] = json!(isolate);
                }
                (&args.worktree, "dartq/debug/exceptionPause", params)
            }
            DebugCommand::Reload(args) => {
                let mut params = json!({"session_id": args.session});
                if let Some(isolate) = &args.isolate {
                    params["isolate"] = json!(isolate);
                }
                if args.force {
                    params["force"] = json!(true);
                }
                (&args.worktree, "dartq/debug/reload", params)
            }
            DebugCommand::Restart(args) => (
                &args.worktree,
                "dartq/debug/restart",
                json!({"session_id": args.session}),
            ),
            DebugCommand::Events(args) => {
                let mut params = json!({
                    "session_id": args.session,
                    "limit": args.limit,
                });
                if let Some(since) = args.since {
                    params["cursor"] = json!(since);
                }
                (&args.worktree, "dartq/debug/events", params)
            }
            DebugCommand::Output(args) => {
                let mut params = json!({
                    "session_id": args.session,
                    "stream": args.stream.wire(),
                    "max_bytes": args.max_bytes,
                });
                if let Some(since) = args.since {
                    params["cursor"] = json!(since);
                }
                (&args.worktree, "dartq/debug/output", params)
            }
        };
        let mut params = params;
        // An absent `-s` rides the daemon's sole-session default: the
        // selector is omitted from the wire, never sent as null.
        if params.get("session_id").is_some_and(Value::is_null) {
            params
                .as_object_mut()
                .expect("params are an object")
                .remove("session_id");
        }
        Request {
            dir: &worktree.dir,
            sdk: worktree.sdk.as_deref(),
            format: worktree.format,
            method,
            params,
        }
    }
}

// ---------------------------------------------------------------------------
// The entry
// ---------------------------------------------------------------------------

pub fn run_entry(args: &DebugArgs) -> u8 {
    let mut request = args.request();
    let root = match std::fs::canonicalize(request.dir) {
        Ok(root) => root,
        Err(error) => {
            eprintln!("error: cannot resolve {}: {error}", request.dir.display());
            return exit::USAGE;
        }
    };
    // A relative entrypoint resolves against the working directory, or
    // against the worktree root when it names no file there
    // ([`crate::face_target`]); the daemon joins a relative one onto the
    // root, so one the working directory resolves elsewhere goes absolute.
    if let Some(script) = request.params.get_mut("script")
        && request.method == "dartq/debug/launch"
        && let Some(path) = script.as_str().map(Path::new)
        && path.is_relative()
    {
        let target = match crate::face_target(path, &root) {
            Ok(target) => target.canonicalize(),
            Err(message) => {
                eprintln!("error: {message}");
                return exit::USAGE;
            }
        };
        if let Ok(target) = target
            && root.join(path).canonicalize().ok() != Some(target.clone())
        {
            *script = json!(target.display().to_string());
        }
    }
    let format = request.format;
    let face_is_status = request.method == "dartq/debug/status";
    let mcp = Mcp::attach(root, request.sdk);
    answer_tier(
        daemon_call(request.method, &request.params, &mcp),
        format,
        face_is_status,
    )
}

/// Prints one proxy outcome per the output contract and maps it to its
/// exit tier. The error line is data on every format — the `msg` key of
/// the debug family's error shape.
fn answer_tier(
    outcome: Result<Value, ProxyError>,
    format: crate::OutputFormat,
    face_is_status: bool,
) -> u8 {
    let emit = |value: &Value| match format {
        crate::OutputFormat::Lon => println!("{}", crate::output::lon_line(value)),
        crate::OutputFormat::Json => println!("{value}"),
        // Only the status listing earns the prose face; every other
        // subcommand is a write-ish operation whose record rides the lon
        // spelling.
        crate::OutputFormat::Text if face_is_status => println!(
            "{}",
            serde_json::to_string_pretty(value).expect("the value pretty-prints")
        ),
        crate::OutputFormat::Text => println!("{}", crate::output::lon_line(value)),
    };
    match outcome {
        Ok(answer) => {
            emit(&answer);
            exit::CLEAN
        }
        Err(ProxyError::Daemon(code, message)) => {
            emit(&json!({"error": {"code": code, "msg": message}}));
            exit::DEBUG_DOMAIN
        }
        Err(ProxyError::Transport(reason)) => {
            eprintln!("dartq: debug: {reason}");
            exit::INTERNAL_ERROR
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// `derive(Args)` brings no `try_parse_from`; parse through the
    /// augmented command the parent `Cli` would splice in.
    fn parse(args: &[&str]) -> Result<DebugArgs, clap::Error> {
        let command = <DebugArgs as clap::Args>::augment_args(clap::Command::new("debug"));
        let matches =
            command.try_get_matches_from(std::iter::once("debug").chain(args.iter().copied()))?;
        <DebugArgs as clap::FromArgMatches>::from_arg_matches(&matches)
    }

    /// The proxy mapping, table-driven: every subcommand parses and maps
    /// to exactly its daemon method with the daemon's own parameter
    /// spellings — the CLI face's whole contract in one place.
    #[test]
    fn every_subcommand_maps_to_its_daemon_request() {
        let cases: Vec<(&[&str], &str, Value)> = vec![
            (
                &["launch", "bin/main.dart"],
                "dartq/debug/launch",
                json!({
                    "script": "bin/main.dart", "kind": "dart",
                    "args": [], "vm_flags": [], "dart_defines": [], "flutter_args": [],
                }),
            ),
            (
                &[
                    "launch",
                    "--kind",
                    "flutter",
                    "--device",
                    "macos",
                    "--flavor",
                    "dev",
                    "--dart-defines",
                    "A=1",
                    "--dart-defines",
                    "B=2",
                    "--flutter-args",
                    "--no-devtools",
                    "--vm-flags",
                    "--enable-asserts",
                    "--cwd",
                    "bin",
                    "--no-pause-on-start",
                    "lib/main.dart",
                ],
                "dartq/debug/launch",
                json!({
                    "script": "lib/main.dart", "kind": "flutter",
                    "args": [], "vm_flags": ["--enable-asserts"],
                    "dart_defines": ["A=1", "B=2"], "flutter_args": ["--no-devtools"],
                    "pause_on_start": false, "cwd": "bin", "device": "macos", "flavor": "dev",
                }),
            ),
            (
                &["launch", "bin/main.dart", "--", "--fast", "-x"],
                "dartq/debug/launch",
                json!({
                    "script": "bin/main.dart", "kind": "dart",
                    "args": ["--fast", "-x"], "vm_flags": [], "dart_defines": [],
                    "flutter_args": [],
                }),
            ),
            (
                &["attach", "--ws-uri", "ws://127.0.0.1:8181/ws"],
                "dartq/debug/attach",
                json!({"ws_uri": "ws://127.0.0.1:8181/ws"}),
            ),
            (
                &["detach", "-s", "3"],
                "dartq/debug/detach",
                json!({"session_id": 3}),
            ),
            (
                &["stop", "--session", "3"],
                "dartq/debug/stop",
                json!({"session_id": 3}),
            ),
            (&["status"], "dartq/debug/status", json!({})),
            (
                &["status", "-s", "2"],
                "dartq/debug/status",
                json!({"session_id": 2}),
            ),
            (
                &["snapshot", "--session", "1", "--isolate", "isolates/7"],
                "dartq/debug/snapshot",
                json!({"session_id": 1, "isolate": "isolates/7"}),
            ),
            (
                &[
                    "evaluate",
                    "-s",
                    "1",
                    "--frame-index",
                    "0",
                    "--isolate",
                    "isolates/7",
                    "count + 1",
                ],
                "dartq/debug/evaluate",
                json!({"session_id": 1, "expression": "count + 1", "frame_index": 0, "isolate": "isolates/7"}),
            ),
            (
                &["step", "--session", "1", "over"],
                "dartq/debug/step",
                json!({"session_id": 1, "option": "over"}),
            ),
            (
                &["pause", "-s", "1", "--isolate", "isolates/7"],
                "dartq/debug/pause",
                json!({"session_id": 1, "isolate": "isolates/7"}),
            ),
            (
                &["resume", "--session", "1"],
                "dartq/debug/resume",
                json!({"session_id": 1}),
            ),
            (
                &[
                    "breakpoint",
                    "add",
                    "-s",
                    "1",
                    "--script",
                    "package:app/main.dart",
                    "--line",
                    "12",
                    "--column",
                    "5",
                    "--condition",
                    "x > 3",
                ],
                "dartq/debug/breakpointAdd",
                json!({
                    "session_id": 1,
                    "location": {"script": "package:app/main.dart", "line": 12, "column": 5},
                    "condition": "x > 3",
                }),
            ),
            (
                &[
                    "breakpoint",
                    "add",
                    "--session",
                    "1",
                    "--function-id",
                    "functions/42",
                ],
                "dartq/debug/breakpointAdd",
                json!({"session_id": 1, "location": {"function_id": "functions/42"}}),
            ),
            (
                &[
                    "breakpoint",
                    "rm",
                    "-s",
                    "1",
                    "--breakpoint-id",
                    "breakpoints/3",
                ],
                "dartq/debug/breakpointRemove",
                json!({"session_id": 1, "breakpoint_id": "breakpoints/3"}),
            ),
            (
                &["exception-pause", "--session", "1", "uncaught"],
                "dartq/debug/exceptionPause",
                json!({"session_id": 1, "mode": "uncaught"}),
            ),
            (
                &["reload", "-s", "1", "--force"],
                "dartq/debug/reload",
                json!({"session_id": 1, "force": true}),
            ),
            (
                &["restart", "--session", "1"],
                "dartq/debug/restart",
                json!({"session_id": 1}),
            ),
            (
                &["events", "-s", "1", "--since", "41", "--limit", "8"],
                "dartq/debug/events",
                json!({"session_id": 1, "limit": 8, "cursor": 41}),
            ),
            (
                &["events", "--session", "1"],
                "dartq/debug/events",
                json!({"session_id": 1, "limit": 64}),
            ),
            (
                &[
                    "output",
                    "-s",
                    "1",
                    "--stream",
                    "stderr",
                    "--since",
                    "9",
                    "--max-bytes",
                    "512",
                ],
                "dartq/debug/output",
                json!({"session_id": 1, "stream": "stderr", "max_bytes": 512, "cursor": 9}),
            ),
            (
                &["output", "--session", "1"],
                "dartq/debug/output",
                json!({"session_id": 1, "stream": "stdout", "max_bytes": 4096}),
            ),
        ];
        for (argv, method, params) in cases {
            let parsed = parse(argv).unwrap_or_else(|error| panic!("parse {argv:?}: {error}"));
            let request = parsed.request();
            assert_eq!(request.method, method, "{argv:?}");
            assert_eq!(request.params, params, "{argv:?}");
            assert_eq!(
                request.dir,
                Path::new("."),
                "the worktree defaults to the cwd: {argv:?}"
            );
        }
        // An explicit worktree rides every subcommand (spot checks) —
        // including after a launch's trailing-arg positional, the
        // shape every e2e incantation uses.
        for argv in [
            &["launch", "bin/main.dart", "--dir", "/w", "--sdk", "/s"][..],
            &["status", "--dir", "/w"][..],
            &["output", "-s", "1", "--dir", "/w"][..],
        ] {
            let parsed = parse(argv).expect("parse");
            let request = parsed.request();
            assert_eq!(request.dir, Path::new("/w"), "{argv:?}");
            assert_eq!(
                request.sdk,
                argv[0].eq("launch").then_some(Path::new("/s")),
                "{argv:?}"
            );
        }
        let launch = parse(&["launch", "bin/main.dart", "--dir", "/w"]).expect("parse");
        match &launch.command {
            DebugCommand::Launch(args) => {
                assert!(
                    args.args.is_empty(),
                    "flags after the script stay flags: {:?}",
                    args.args
                );
            }
            _ => panic!("expected launch"),
        }
    }

    /// The drift gate: one parse per subcommand emits exactly the daemon
    /// family it serves — no method invented, none missing, no typo.
    #[test]
    fn the_emitted_family_is_exactly_the_daemons_debug_requests() {
        let argvs: [&[&str]; 17] = [
            &["launch", "bin/main.dart"],
            &["attach", "--ws-uri", "ws://x"],
            &["detach", "--session", "1"],
            &["stop", "-s", "1"],
            &["status"],
            &["snapshot", "--session", "1", "--isolate", "isolates/1"],
            &["evaluate", "-s", "1", "1 + 1"],
            &["step", "--session", "1", "into"],
            &["pause", "-s", "1"],
            &["resume", "--session", "1"],
            &[
                "breakpoint",
                "add",
                "-s",
                "1",
                "--script",
                "s.dart",
                "--line",
                "1",
            ],
            &[
                "breakpoint",
                "rm",
                "--session",
                "1",
                "--breakpoint-id",
                "b/1",
            ],
            &["exception-pause", "-s", "1", "all"],
            &["reload", "--session", "1"],
            &["restart", "-s", "1"],
            &["events", "--session", "1"],
            &["output", "-s", "1"],
        ];
        let mut emitted: Vec<&str> = argvs
            .iter()
            .map(|argv| parse(argv).expect("parse").request().method)
            .collect();
        emitted.sort_unstable();
        let mut served = dartq_daemon::DEBUG_REQUESTS.to_vec();
        served.sort_unstable();
        assert_eq!(
            emitted, served,
            "the CLI family mirrors the daemon family 1:1"
        );
    }

    /// The sole-session default: with no `-s`, every driving verb parses
    /// and sends no `session_id` at all (never `null`) — the daemon picks
    /// the sole live session or answers the machine-coded miss.
    #[test]
    fn no_selector_omits_the_session_from_the_wire() {
        let argvs: [&[&str]; 15] = [
            &["detach"],
            &["stop"],
            &["status"],
            &["snapshot", "--isolate", "isolates/1"],
            &["evaluate", "n", "--frame-index", "0"],
            &["step", "over"],
            &["pause"],
            &["resume"],
            &["breakpoint", "add", "--script", "s.dart", "--line", "1"],
            &["breakpoint", "rm", "--breakpoint-id", "b/1"],
            &["exception-pause", "all"],
            &["reload"],
            &["restart"],
            &["events"],
            &["output"],
        ];
        for argv in argvs {
            let parsed = parse(argv).unwrap_or_else(|e| panic!("{argv:?}: {e}"));
            let params = parsed.request().params;
            assert!(params.get("session_id").is_none(), "{argv:?}: {params}");
        }
        // Both explicit spellings land on the same wire key.
        for argv in [
            &["resume", "-s", "4"][..],
            &["resume", "--session", "4"][..],
        ] {
            assert_eq!(
                parse(argv).expect("parse").request().params,
                json!({"session_id": 4})
            );
        }
    }

    /// The grammar's refusal set: required selectors, the mutually
    /// exclusive breakpoint shapes, and the enum-spelled words — and
    /// hyphenated selector spellings (`--session-id` is not a flag).
    #[test]
    fn malformed_requests_are_usage_errors() {
        for argv in [
            &["launch"][..],
            &["attach"][..],
            &["resume", "--session-id", "1"][..],
            &["snapshot", "--session", "1"][..],
            &["evaluate", "-s", "1"][..],
            &["step", "--session", "1"][..],
            &["step", "-s", "1", "sideways"][..],
            &["exception-pause", "--session", "1", "sometimes"][..],
            &["output", "-s", "1", "--stream", "stdin"][..],
            &["breakpoint", "add", "--session", "1", "--script", "s.dart"][..],
            &["breakpoint", "add", "-s", "1", "--line", "5"][..],
            &["breakpoint", "add", "--session", "1", "--column", "3"][..],
            &[
                "breakpoint",
                "add",
                "-s",
                "1",
                "--function-id",
                "f/1",
                "--line",
                "5",
            ][..],
            &["breakpoint", "rm", "--session", "1"][..],
            &["bogus"][..],
        ] {
            assert!(parse(argv).is_err(), "`{argv:?}` must be the usage tier");
        }
    }

    /// The output contract's tier mapping: answers ride stdout at 0, a
    /// daemon domain error is data at 1, a transport failure is internal
    /// at 4.
    #[test]
    fn answer_tier_maps_outcomes_to_exit_codes() {
        assert_eq!(
            answer_tier(Ok(json!({"ok": true})), crate::OutputFormat::Lon, false),
            exit::CLEAN
        );
        assert_eq!(
            answer_tier(
                Err(ProxyError::Daemon(
                    -32001,
                    "DARTQ/DEBUG/NO_SUCH_SESSION: session 1 is not live".into()
                )),
                crate::OutputFormat::Lon,
                false
            ),
            exit::DEBUG_DOMAIN
        );
        assert_eq!(
            answer_tier(
                Err(ProxyError::Transport("no resident session".into())),
                crate::OutputFormat::Lon,
                false
            ),
            exit::INTERNAL_ERROR
        );
    }

    /// The full path against a really-served session stays at the
    /// process level (the e2e suite's debug leg drives `session start`
    /// and the real detached server): the in-process serve loop's 1 s
    /// idle reaper races a second `ensure` under parallel test load —
    /// and a take-over would spawn a stray detached server mid-test.
    /// Here the tiers beyond the daemon answer (the usage tier) stay
    /// unit-covered through the same `run_entry` path.
    #[test]
    fn run_entry_answers_the_usage_tier_for_an_unresolvable_worktree() {
        let gone = std::env::temp_dir().join(format!("dqs-debug-gone-{}", std::process::id()));
        let dir = gone.display().to_string();
        assert_eq!(
            run_entry(&parse(&["status", "--dir", &dir]).expect("parse")),
            exit::USAGE
        );
    }
}
