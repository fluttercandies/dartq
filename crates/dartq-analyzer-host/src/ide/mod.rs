//! Answering `dartq analyze` from the IDE's own analysis server.
//!
//! The IDE runs its analysis server through the dartq trampoline
//! (`~/.dartq/ide/trampoline.dart`, written by `dartq ide enable`):
//! VS Code (Dart-Code) through `dart.analyzerPath`, speaking LSP;
//! JetBrains through the `dart.server.vm.options` property, speaking the
//! classic protocol (`language-server --protocol=analyzer`). The
//! trampoline starts `dartq ide proxy` on its own stdio: the stock
//! `dart language-server`, with dartq between it and the IDE. The proxy
//! forwards every message as it came, watches what it needs, and serves
//! the diagnostics the server published over a unix socket (`ask`) —
//! only when it can prove they are the rows `dart analyze` would report.
//! Everything else is a refusal with its reason, and the caller takes the
//! official path unchanged. The whole face is off unless the IDE
//! integration is on ([`mode`]).
//!
//! Both protocols share the session, the admission, the freshness
//! baseline, the query loop and the endpoint (`proxy`); each brings its
//! framing, its observations and its pin (`lsp`, `legacy`).
//!
//! # Why an answer equals `dart analyze`
//!
//! * **Same analyzer.** The server runs on the SDK the request resolved
//!   (root and version match), at a version whose server was read for
//!   this proof (3.11, 3.12 and 3.13, per protocol: `Wire::VERIFIED`), with no
//!   argument outside a whitelist that changes nothing analyzed.
//! * **Same contexts and coverage.** The aims' one workspace root is the
//!   IDE's one root spelled canonically — LSP: the server's roots are its
//!   workspace folders (`_refreshAnalysisRoots`); classic: the one
//!   `included` root of `analysis.setAnalysisRoots` — and the resident
//!   server's are the same root; several roots (nested or not) refuse,
//!   their contexts being another split. LSP: no folder is excluded by
//!   IDE configuration and `onlyAnalyzeProjectsWithOpenFiles` is off.
//!   Classic: an `excluded` folder inside the root refuses when it holds
//!   a Dart file the analyzer would analyze — a folder with a dot-named
//!   component below the root holds none (`ContextRootImpl._isExcluded`
//!   skips every such path, and `ContextLocator` finds no context root
//!   inside a dot folder), so JetBrains' `.idea` and `.dart_tool` do not
//!   count, and a `build` holding Dart files does; a later root change
//!   refuses for good. No options file configures analyzer plugins the
//!   server runs (whose completion the LSP does not report, and whose
//!   status the classic one folds into its own): a workspace whose
//!   plugins the sidecar admits has them moved out of the server
//!   (`offload`) — the server's rows are then plugin-free, and the plugin
//!   rows come from the sidecar behind its own barrier (the response to
//!   a request issued after every earlier one answered, the pins re-read).
//! * **Same content.** Before the message the server first reads the
//!   workspace for — LSP `initialized` (the server sets its roots in that
//!   handler), the classic protocol's first `analysis.setAnalysisRoots` —
//!   reaches the server, the proxy arms the freshness watcher and takes
//!   its baseline (`crate::watch`'s `Freshness`: watcher first, then the
//!   walk, so no change slips between them). A file whose stat still
//!   equals the baseline is analyzed with the bytes the baseline saw. A
//!   file the watcher reports changed enters the uncertain set, a Dart
//!   file that appeared or vanished the moved set (below); a non-Dart
//!   file the server or `dart analyze` reads changing (`inputs`: the
//!   files the server's watcher rebuilds its contexts on, the options
//!   include chains under both the chain's spelling and the one its links
//!   resolve to, the manifests when a chain enables their checks), or a
//!   path pubspec validation asks about appearing or vanishing (an
//!   asset, a path dependency, a screenshot, a workspace member:
//!   `crate::pubspec_paths`, re-probed on every check, as no event
//!   reports them), sticks the session to refusal (the server rebuilds contexts off its
//!   own watcher, with no barrier to wait on, or keeps what it read); the
//!   copies a build directory writes count for nothing. Dart files in a
//!   dot folder below the root are analyzed by neither side
//!   (`ContextRootImpl._isExcluded`), but one a package config names as a
//!   package root (a synthetic package under `.dart_tool`, such as
//!   `flutter_gen`) both read as a dependency: the walk takes such a root
//!   on its own, so its files are pinned like any other; the rest of a
//!   dot folder (build_runner's `.dart_tool/build/generated` copies) no
//!   one reads. The IDE's
//!   documents — LSP open documents, classic overlays — are tracked edit
//!   by edit exactly as the server applies them (`text`); any that
//!   differs from its file refuses (`dart analyze` reads the disk, the
//!   server the buffer).
//! * **Moved files.** A Dart file that appears after the server built
//!   its contexts is analyzed once its driver adds it (`addFile`); one
//!   that vanishes changes its importers once a driver re-reads it
//!   (`changeFile`). The server's own watcher does both
//!   (`ContextManagerImpl._handleWatchEvent`), at a time no message
//!   orders, so the pin does them itself, before the settle: classic
//!   `analysis.updateContent` adds every file it touches to the driver
//!   whose root analyzes it and changes it in every driver; LSP
//!   `onOverlayCreated` adds it only when the content differs from what
//!   the driver last read, so a moved file's pin opens with a comment
//!   naming the proxy and the round appended (a text no file or earlier
//!   overlay held), and — when the IDE holds the file — reopens the
//!   IDE's document so, then changes it back to the IDE's text at the
//!   IDE's version (the IDE may then see the marked text's pushes —
//!   diagnostics, outlines — before the restored text's, and a request
//!   in flight on that document, a rename or refactoring, answers
//!   `ContentModified`: `lsp`'s `pin_frames`). A vanished file is pinned empty; it stays added, and
//!   a file that does not exist yields no diagnostic (`LibraryAnalyzer`
//!   skips lints there, an empty unit has nothing else to report). What
//!   the watcher does later only re-reads the same disk: an `addFile` of
//!   an added file, a `changeFile`, a `removeFile` of a file that is gone
//!   (whose `applyFileRemoved` publishes the empty list the pin already
//!   led to); an event arriving while the pin's overlay stands is
//!   dropped (`hasOverlay`), the pin having done its work. A nested
//!   context root excludes its folder from the outer one
//!   (`ContextLocator`), so the one driver the pin adds to is the
//!   watcher's.
//!
//!   One `removeFile` is not of a file that is gone: a file deleted and
//!   created again whose deletion the watcher takes in alone drops a file
//!   that exists — published empty — until the `ADD` that follows. The pin
//!   adds the file back, so the proof needs that deletion handled before
//!   the pin, and it is (`package:watcher` at the `tools_rev` of 3.11.6,
//!   3.12.2 and 3.13.7, which agree on all of it):
//!   * macOS: a batch of FSEvents is collected by a zero-duration
//!     `Timer.run` (`batchNearbyMicrotasksAndConvertEvents`); in its
//!     callback `DirectoryTree._pollPathSegment` asks the disk
//!     (`typeSync`) and emits `REMOVE` only for a path that does not
//!     exist then — before the recreation the pin's read observed — and
//!     the event reaches `MessageScheduler.add` through stream microtasks
//!     alone (`ContextManagerImpl._scheduleWatchEvent`). The pin's
//!     message, queued at the isolate after that read, is handled in a
//!     later turn, so the scheduler (strictly first in, first out) holds
//!     the deletion first.
//!   * Linux: `_FileSystemWatcher` reads inotify until nothing is left
//!     (`_eventsStreamFromSocket`), so a deletion read alone was read
//!     before the recreation; `WatchTree` decides `REMOVE` from that
//!     batch without asking the disk, but hands it on through the same
//!     `Timer.run`, whose message (`_Timer._notifyZeroHandler`) is queued
//!     only once the turn that read the event runs its microtasks — after
//!     the read, possibly after the pin's message. So a round pinning a
//!     file that changed or moved first sends a request and waits for
//!     its response ([`proxy`]'s `Wire::barrier`), issued after the pin's
//!     read: by then the turn that read the deletion has ended and its
//!     timer's message is queued ahead of the pin's.
//!
//!   The walk names a file deleted and created again as changed — its
//!   inode differs — or, under an inode the deletion freed with its size
//!   and mtime kept, as touched (its ctime moved); both are pinned. Other
//!   platforms run `package:watcher`'s polling watcher, which this does
//!   not cover: every query there refuses.
//!
//!   All of this rests on **path identity**: the files the walk spells
//!   are the files the server's watcher and `dart analyze` spell. Two
//!   things break it, and each refuses for the session's life, naming
//!   what broke it. A symbolic link to a directory the walk follows into
//!   a Dart file or an input: the walk spells what lies below under the
//!   link's target, where the analyzer spells it under the link; and the
//!   server's watcher does not follow links, so a link that appears or
//!   vanishes changes `dart analyze`'s files with no event the server
//!   takes in — the session refuses once a followed link's target holds a
//!   Dart file or an input (`inputs`), or a moved file is a link, lies
//!   below one or outside the walked roots. A link into a tree of neither
//!   (a framework's `Versions/Current`, a CocoaPods header folder, a
//!   `node_modules` package) changes nothing either side analyzes; nor
//!   does a link that dangles, while it dangles — neither side lists
//!   anything through it. Its target can appear with no event either
//!   side takes in (the server's watcher does not follow links, and
//!   the freshness watcher streams no target that does not exist), so
//!   every check re-probes the dangling links the last walk met and
//!   walks once one resolves (`crate::snapshot::links_moved`): what it
//!   reaches then falls under the rules above. A link to a file is spelled
//!   under its own name by the walk, the server and `dart analyze` alike;
//!   an edit of its target names the target alone — or nothing, outside
//!   the watched trees — so every check also re-stats the files the walk
//!   reached through such a link, and one whose stat moved surfaces, after
//!   the walk that records it, as a changed file: pinned like any other.
//!   So does a recorded file with other hard links, written through a
//!   name outside the watched trees: neither watcher hears of it.
//!   A spelling the file system folds onto another (a
//!   case-only rename on APFS or HFS+, a rename between Unicode
//!   normalizations): the old name still opens the file, so the watcher
//!   reports no `REMOVE` for it and the server keeps analyzing both
//!   names, while the walk lists only the new one — the session refuses
//!   once a name the walk holds in a moved file's folder opens though the
//!   folder no longer lists it.
//! * **Pinned and settled.** A query pins every uncertain file the IDE
//!   does not hold and every moved file, plus — when none of those is a
//!   file the server reported on — one it did, so the pin always gives
//!   the server work;
//!   its bytes are read under a stable stat. Then it waits for an
//!   analysis that provably postdates the pin, so every answer stands
//!   behind an idle that follows everything the IDE sent:
//!   * LSP: `didOpen` then `didClose` (both handled synchronously; the
//!     close is an unconditional `changeFile`, so the server re-reads the
//!     file), then `experimental/echo`; the server's message scheduler
//!     starts these handlers in order, so the echo's response follows the
//!     change's registration. The proof is an `ANALYZING` progress cycle
//!     *created after* that response, ended (an IDE without
//!     `workDoneProgress` refuses: `$/analyzerStatus` carries no such
//!     order): the server creates the token only on a busy status it
//!     handles while no cycle is in progress, that status was handled
//!     after the registration — and, as [`crate::server`]'s
//!     `Server::update` argues, decided after it — and the cycle's `end`
//!     is sent for an idle that follows it, with every result (published
//!     before the status) already out. An `end` alone proves nothing: the
//!     server ends a cycle asynchronously, after awaiting the token's
//!     creation, and a busy status handled meanwhile is folded into the
//!     cycle being ended; and the pin's own cycle is in practice created
//!     just *ahead* of the echo response. So the pin waits for the server
//!     to be between cycles, pins, and when no cycle was created after
//!     the first response, pins again: that round's cycle is. A pin no
//!     fresh cycle follows refuses.
//!   * Classic: `analysis.updateContent` adding the bytes, then one
//!     removing the overlay (the server re-reads the disk); the first
//!     `server.status` idle past the remove's response is the proof —
//!     `Server::update`'s argument, which holds for a batch the IDE's
//!     requests share with the pin (`legacy` has it in full), and the
//!     status is written synchronously on the scheduler's decision, so
//!     one round suffices.
//!
//!   After the settle the watcher is checked again and the IDE's
//!   document traffic compared: any movement re-pins (at most three
//!   times).
//! * **Lossless rows.** Classic rows are the server's own
//!   `analysis.errors`, the very rows dartdev reads, file URIs spelled
//!   back as paths. LSP diagnostics are rebuilt into those rows without
//!   guessing, or the query refuses (`rows`); offsets are computed over
//!   the texts the final round proved — the documents it compared to
//!   disk, the bytes it pinned — and any other file is read after that
//!   round and covered by one more check of the watcher and the IDE's
//!   document traffic: movement refuses.
//!
//! The proxy never sends the IDE anything of its own: responses to its
//! own `dartq-<n>` requests are swallowed, and (LSP) the outline-family
//! notifications of documents only the proxy opened are dropped. It
//! writes only the server's lines to stdout and nothing to stderr that a
//! client would take for a crash (JetBrains turns `Unhandled exception:`
//! lines into fatal errors). Any internal fault turns the session into
//! pure pass-through, refusing every query; a settle that times out
//! refuses every query for a minute after it, rather than have each wait
//! the bound out again. Nothing at the proxy's start exits it but the
//! server's own spawn failing — the same command the stock route would
//! run, so there is nothing to fall back to; a dartq that fails its probe
//! the trampoline answers with the stock server. The proxy exits with its
//! parent, the server with the proxy.
//!
//! # Risks
//!
//! * **Silent analysis exceptions.** The stock server swallows an
//!   exception inside analysis and reports only what it got through, so
//!   a short result looks like a clean one. An error it does surface
//!   (LSP `window/showMessage` of type error, classic `server.error`)
//!   refuses the session for good; the silent ones are not made loud —
//!   that flag would change what the IDE's user sees — and only
//!   `DARTQ_IDE=shadow`'s comparison finds them.

pub mod enable;
#[cfg(unix)]
pub(crate) mod glob;
#[cfg(unix)]
mod inputs;
#[cfg(unix)]
mod legacy;
#[cfg(unix)]
mod lsp;
#[cfg(unix)]
mod lsp_plugins;
#[cfg(unix)]
mod offload;
#[cfg(all(test, unix))]
mod offload_live;
#[cfg(unix)]
mod proxy;
pub(crate) mod rows;
pub(crate) mod text;

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::Aim;
#[cfg(unix)]
use crate::covered;
#[cfg(unix)]
use crate::report::Report;
use crate::report::Row;
#[cfg(unix)]
use crate::support::Sdk;

/// The trampoline's source: `dartq ide enable` writes it to
/// `~/.dartq/ide/trampoline.dart`, `enable --project` into a repository.
pub const TRAMPOLINE: &str = include_str!("trampoline.dart");

/// How the client uses the IDE: `On` asks it before starting a resident
/// server, `Shadow` answers as always and compares the IDE's answer on
/// stderr.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Off,
    On,
    Shadow,
}

/// [`mode_for`] with no workspace: the environment and the global tier.
#[must_use]
pub fn mode() -> Mode {
    mode_for(&[])
}

/// The IDE face's mode for a run over `roots`: `DARTQ_IDE` (`0`, `1`,
/// `shadow`) when set to one of those, else `ide.enabled` of the
/// governing `dartq.yaml` (project over global; set by `dartq ide
/// enable`), else off.
#[must_use]
pub fn mode_for(roots: &[PathBuf]) -> Mode {
    match std::env::var("DARTQ_IDE").as_deref().map(str::trim) {
        Ok("0") => return Mode::Off,
        Ok("1") => return Mode::On,
        Ok("shadow") => return Mode::Shadow,
        _ => {}
    }
    let (global, project) = crate::official_yaml::tier_texts(roots);
    if ide_enabled(global.as_deref(), project.as_deref()) == Some(true) {
        Mode::On
    } else {
        Mode::Off
    }
}

/// `ide.enabled` as a bool, project over global. An unreadable or
/// non-bool value falls through to the next tier.
pub(crate) fn ide_enabled(global: Option<&str>, project: Option<&str>) -> Option<bool> {
    let read = |text: Option<&str>| {
        let value: serde_yaml::Value = serde_yaml::from_str(text?).ok()?;
        value.get("ide")?.get("enabled")?.as_bool()
    };
    read(project).or_else(|| read(global))
}

/// `<cache>/dartq/ide`.
pub(crate) fn root() -> PathBuf {
    crate::cache_root()
        .parent()
        .expect("the analyzer cache sits under dartq's")
        .join("ide")
}

/// Creates `dir` (and its parents), the user's alone where the platform
/// has modes.
pub(crate) fn private_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)
    }
}

/// A session's refusal while its first analysis runs. A query refused
/// for this alone is worth waiting out ([`crate::client`]); joined with
/// any other reason it is not.
pub(crate) const FIRST_ANALYSIS: &str = "the IDE has not finished its first analysis";

/// What the user can do about one refusal `reason`, when anything.
#[must_use]
pub fn next_step(reason: &str) -> Option<&'static str> {
    const RESTART: &str = "restart the IDE's analysis server (VS Code: \"Dart: Restart Analysis \
                           Server\"; JetBrains: the restart button of the Dart Analysis tool window)";
    let steps: [(&str, &str); 15] = [
        (
            FIRST_ANALYSIS,
            "wait for the IDE's analysis (dartq analyze waits for it unless a warm resident \
             analyzer answers or --no-queue is given)",
        ),
        ("analyzer input", RESTART),
        // A case-only rename: the restarted server lists the new spelling
        // alone. A symbolic link stays what it is across a restart.
        ("the file system folds onto another", RESTART),
        ("workspace folders changed", RESTART),
        ("reported an error", RESTART),
        ("server.error", RESTART),
        ("internal fault", RESTART),
        ("unsaved edits", "save the file in the IDE"),
        ("workspace folders", "open one folder per IDE window"),
        (
            "is not a verified LSP server",
            "run the IDE on Dart 3.11, 3.12 or 3.13",
        ),
        (
            "is not a verified legacy server",
            "run the IDE on Dart 3.11, 3.12 or 3.13",
        ),
        (
            "is not a verified line (a pre-release)",
            "run the IDE on a Dart 3.11, 3.12 or 3.13 release",
        ),
        (
            "is not a verified SDK line",
            "run the IDE on Dart 3.12 or 3.13 (the plugin sidecar's lines)",
        ),
        (
            "the IDE runs Dart",
            "run dartq analyze on the IDE's SDK (or point the IDE at this one)",
        ),
        ("settle timed out recently", "retry in a minute"),
    ];
    steps
        .iter()
        .find(|(cause, _)| reason.contains(cause))
        .map(|(_, step)| *step)
}

/// The 16-hex-digit key of a canonical workspace folder.
fn key(folder: &Path) -> String {
    hex::encode(&blake3::hash(folder.as_os_str().as_encoded_bytes()).as_bytes()[..8])
}

/// `<ide>/<key>.json`: one IDE session's endpoint for one folder.
fn endpoint_path(folder: &Path) -> PathBuf {
    root().join(format!("{}.json", key(folder)))
}

/// What a live proxy registers per workspace folder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Endpoint {
    pub pid: u32,
    /// The proxy's process start time — the pid-reuse guard.
    pub started: u64,
    pub folder: PathBuf,
    pub sdk_root: PathBuf,
    pub sdk_version: String,
    pub socket: PathBuf,
    /// Why the endpoint cannot serve though its proxy runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fault: Option<String>,
}

impl Endpoint {
    fn read(path: &Path) -> Option<Self> {
        serde_json::from_slice(&std::fs::read(path).ok()?).ok()
    }

    #[cfg(unix)]
    fn alive(&self) -> bool {
        dartq_toolchain::proc::is(self.pid, self.started)
    }
}

/// The IDE workspace folder that holds every aim: the nearest ancestor of
/// the first aim with a registered session whose folder contains the rest.
/// A pub workspace member's run aims at its package while the IDE opened
/// the workspace; the session's answer for the member's files is the one
/// `dart analyze <member>` gives, because both locate the same context
/// root for those files (the workspace root, `ContextLocator`) and every
/// diagnostic is a function of a library and its context, not of which
/// other files the context analyzes — save the analyzer plugins, which
/// run over the whole included set once one context enables them, so
/// aims whose contexts enable other plugins than the folder's refuse
/// (`client::ide_report`). Whether that holds for the aims is
/// the session's admission; this only finds the session to ask.
/// Returns the folder with the aims spelled canonically, as the session
/// compares them.
#[must_use]
pub(crate) fn serving_folder(aims: &[Aim]) -> Option<(PathBuf, Vec<Aim>)> {
    serving_folder_in(&root(), aims)
}

/// [`serving_folder`] over the endpoints under `endpoints`.
fn serving_folder_in(endpoints: &Path, aims: &[Aim]) -> Option<(PathBuf, Vec<Aim>)> {
    let aims: Vec<Aim> = aims
        .iter()
        .map(|aim| match aim {
            Aim::Dir(path) => std::fs::canonicalize(path).ok().map(Aim::Dir),
            Aim::File(path) => std::fs::canonicalize(path).ok().map(Aim::File),
        })
        .collect::<Option<_>>()?;
    let path = |aim: &Aim| match aim {
        Aim::Dir(path) | Aim::File(path) => path.clone(),
    };
    let first = path(aims.first()?);
    let folder = first.ancestors().find_map(|folder| {
        let endpoint = Endpoint::read(&endpoints.join(format!("{}.json", key(folder))))?;
        (endpoint.folder == folder && aims.iter().all(|aim| path(aim).starts_with(folder)))
            .then(|| folder.to_path_buf())
    })?;
    Some((folder, aims))
}

/// One query aim on the wire: `{"dir": path}` or `{"file": path}`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum WireAim {
    Dir(PathBuf),
    File(PathBuf),
}

impl From<&Aim> for WireAim {
    fn from(aim: &Aim) -> Self {
        match aim {
            Aim::Dir(dir) => Self::Dir(dir.clone()),
            Aim::File(file) => Self::File(file.clone()),
        }
    }
}

impl From<WireAim> for Aim {
    fn from(aim: WireAim) -> Self {
        match aim {
            WireAim::Dir(dir) => Self::Dir(dir),
            WireAim::File(file) => Self::File(file),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Query {
    pub folder: PathBuf,
    pub aims: Vec<WireAim>,
    pub sdk_root: PathBuf,
    pub sdk_version: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct Answer {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files: Option<Vec<(String, Vec<Row>)>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The plugin rows came from the session's plugin sidecar.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub plugins: bool,
}

/// How long the client waits for the IDE: past the proxy's own settle
/// bound (120 s).
#[cfg(unix)]
pub(crate) const ANSWER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(130);

/// How long `dartq ide status` waits for one session: a status answer
/// reads the session's state and never waits on the server.
#[cfg(unix)]
const STATUS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// One request line to `socket`, one answer line back within `timeout`.
#[cfg(unix)]
fn call(
    socket: &Path,
    request: &impl Serialize,
    timeout: std::time::Duration,
) -> Result<serde_json::Value, String> {
    use std::io::{BufRead, BufReader, Write};

    let stream = std::os::unix::net::UnixStream::connect(socket)
        .map_err(|error| format!("cannot reach the IDE session: {error}"))?;
    stream
        .set_write_timeout(Some(std::time::Duration::from_millis(500)))
        .and_then(|()| stream.set_read_timeout(Some(timeout)))
        .map_err(|error| format!("socket setup failed: {error}"))?;
    let mut line = serde_json::to_vec(request).expect("a request serializes");
    line.push(b'\n');
    (&stream)
        .write_all(&line)
        .map_err(|error| format!("the IDE session took no request: {error}"))?;
    let mut answer = String::new();
    BufReader::new(&stream)
        .read_line(&mut answer)
        .map_err(|error| format!("the IDE session never answered: {error}"))?;
    serde_json::from_str(&answer).map_err(|_| "the IDE session answered garbage".to_owned())
}

/// The IDE's report over `aims` under the workspace `folder`, or why the
/// IDE cannot give it.
#[cfg(unix)]
pub(crate) fn ask(folder: &Path, aims: &[Aim], sdk: &Sdk) -> Result<Report, String> {
    ask_with_plugins(folder, aims, sdk, ANSWER_TIMEOUT).map(|(report, _)| report)
}

/// When runs began waiting for the first analysis of the IDE session
/// that serves `folder` — now, when none did — recorded beside its
/// endpoint (`<key>.wait`) for that session alone: every run of the
/// session shares one wait, so no run waits again once it ran out,
/// even a run killed before its own bound. `None` without a session.
#[cfg(unix)]
pub(crate) fn waiting_since(folder: &Path) -> Option<std::time::SystemTime> {
    waiting_since_in(&root(), folder, std::time::SystemTime::now())
}

/// The first analysis' shared wait start of one session.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Wait {
    pid: u32,
    started: u64,
    /// Milliseconds since the Unix epoch.
    since: u64,
}

/// [`waiting_since`] over the endpoints under `endpoints`, `now` the
/// start a first waiter records.
#[cfg(unix)]
fn waiting_since_in(
    endpoints: &Path,
    folder: &Path,
    now: std::time::SystemTime,
) -> Option<std::time::SystemTime> {
    let endpoint = Endpoint::read(&endpoints.join(format!("{}.json", key(folder))))
        .filter(|endpoint| endpoint.folder == folder)?;
    let path = endpoints.join(format!("{}.wait", key(folder)));
    let millis = |at: std::time::SystemTime| {
        at.duration_since(std::time::UNIX_EPOCH).map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        })
    };
    let recorded = std::fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Wait>(&bytes).ok())
        .filter(|wait| wait.pid == endpoint.pid && wait.started == endpoint.started);
    let since = match recorded {
        Some(wait) => wait.since,
        None => {
            let wait = Wait {
                pid: endpoint.pid,
                started: endpoint.started,
                since: millis(now),
            };
            // Unrecorded, the wait is this run's alone: still bounded.
            let _ = crate::write_replacing(&path, &serde_json::to_vec(&wait).expect("serializes"));
            wait.since
        }
    };
    Some(std::time::UNIX_EPOCH + std::time::Duration::from_millis(since))
}

/// [`ask`], with whether the plugin rows came from the IDE session's
/// plugin sidecar, waiting at most `timeout` for the answer.
#[cfg(unix)]
pub(crate) fn ask_with_plugins(
    folder: &Path,
    aims: &[Aim],
    sdk: &Sdk,
    timeout: std::time::Duration,
) -> Result<(Report, bool), String> {
    let endpoint = Endpoint::read(&endpoint_path(folder))
        .filter(|endpoint| endpoint.folder == folder)
        .ok_or_else(|| format!("no IDE session serves {}", folder.display()))?;
    // A dead session's fault is history; one without a start time (the
    // fault that it has none) cannot be told dead, so it says its fault.
    if endpoint.started != 0 && !endpoint.alive() {
        return Err("the IDE session that served this workspace is gone".into());
    }
    if let Some(fault) = &endpoint.fault {
        return Err(fault.clone());
    }
    if endpoint.sdk_root != sdk.root || endpoint.sdk_version != sdk.version.to_string() {
        return Err(format!(
            "the IDE runs Dart {} at {}",
            endpoint.sdk_version,
            endpoint.sdk_root.display()
        ));
    }
    let query = Query {
        folder: folder.to_path_buf(),
        aims: aims.iter().map(WireAim::from).collect(),
        sdk_root: sdk.root.clone(),
        sdk_version: sdk.version.to_string(),
    };
    let answer: Answer = serde_json::from_value(call(&endpoint.socket, &query, timeout)?)
        .map_err(|_| "the IDE session answered garbage".to_owned())?;
    if !answer.ok {
        return Err(answer.reason.unwrap_or_else(|| "refused".into()));
    }
    let files = answer.files.unwrap_or_default();
    let scoped: Vec<(&str, Vec<Row>)> = files
        .iter()
        .filter(|(file, _)| covered(Path::new(file), aims))
        .map(|(file, rows)| (file.as_str(), rows.clone()))
        .collect();
    Ok((
        Report::from_files(scoped.iter().map(|(file, rows)| (*file, rows.as_slice()))),
        answer.plugins,
    ))
}

/// `dartq ide status`: one JSON line per registered folder, live or not.
#[cfg(unix)]
#[must_use]
pub fn status() -> Vec<String> {
    let mut lines = Vec::new();
    let mut entries: Vec<PathBuf> = std::fs::read_dir(root())
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect();
    entries.sort();
    for path in entries {
        let Some(endpoint) = Endpoint::read(&path) else {
            continue;
        };
        let mut line = serde_json::json!({
            "folder": endpoint.folder,
            "pid": endpoint.pid,
            "alive": endpoint.alive(),
            "sdk_root": endpoint.sdk_root,
            "sdk_version": endpoint.sdk_version,
        });
        if let Some(fault) = &endpoint.fault {
            line["fault"] = fault.as_str().into();
        }
        // A proxy killed outright leaves its endpoint behind: reported
        // once, then removed (a pid without a start time cannot be told
        // dead, and stays).
        if endpoint.started != 0 && !endpoint.alive() {
            if !endpoint.socket.as_os_str().is_empty() {
                let _ = std::fs::remove_file(&endpoint.socket);
            }
            let _ = std::fs::remove_file(&path);
            let _ = std::fs::remove_file(path.with_extension("wait"));
            line["removed"] = true.into();
        }
        if endpoint.alive() && !endpoint.socket.as_os_str().is_empty() {
            let asked = call(
                &endpoint.socket,
                &serde_json::json!({ "status": endpoint.folder }),
                STATUS_TIMEOUT,
            );
            match asked {
                Ok(serde_json::Value::Object(session)) => {
                    line.as_object_mut().expect("an object").extend(session);
                    let mut next: Vec<&str> = line["reasons"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|reason| next_step(reason.as_str()?))
                        .collect();
                    next.sort_unstable();
                    next.dedup();
                    if !next.is_empty() {
                        line["next"] = next.into();
                    }
                }
                Ok(_) => line["error"] = "the IDE session answered garbage".into(),
                Err(error) => line["error"] = error.into(),
            }
        }
        lines.push(line.to_string());
    }
    lines
}

/// `dartq ide proxy`: the language server between the IDE and `dart`'s
/// SDK; returns the server's exit code.
#[cfg(unix)]
pub fn proxy(dart: &Path, args: &[String]) -> u8 {
    proxy::run(dart, args)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The switch reads `ide.enabled`, the project tier over the global.
    #[test]
    fn the_switch_reads_ide_enabled_project_over_global() {
        let on = "ide:\n  enabled: true\n";
        let off = "ide:\n  enabled: false\n";
        assert_eq!(ide_enabled(None, None), None);
        assert_eq!(ide_enabled(Some(on), None), Some(true));
        assert_eq!(ide_enabled(Some(on), Some(off)), Some(false));
        assert_eq!(ide_enabled(Some(off), Some("memory: {}\n")), Some(false));
        assert_eq!(ide_enabled(Some(on), Some("ide: [")), Some(true));
        assert_eq!(
            ide_enabled(Some("ide:\n  enabled: yes please\n"), None),
            None
        );
    }

    /// The trampoline has no placeholder left: `enable` copies it as is.
    #[test]
    fn the_trampoline_needs_no_rewrite() {
        assert!(!TRAMPOLINE.contains("DARTQ_BINARY"));
    }

    /// The serving folder is the nearest registered ancestor of the first
    /// aim that holds every aim, with the aims spelled canonically; a
    /// folder registered under another spelling, or one that leaves an aim
    /// outside, serves nothing.
    #[test]
    fn the_serving_folder_is_the_nearest_registered_ancestor_holding_every_aim() {
        let scratch = tempfile::tempdir().expect("tempdir");
        let base = std::fs::canonicalize(scratch.path()).expect("canonical");
        let endpoints = base.join("endpoints");
        let workspace = base.join("ws");
        let member = workspace.join("packages").join("member");
        let other = workspace.join("packages").join("other");
        for dir in [&endpoints, &member.join("lib"), &other.join("lib")] {
            std::fs::create_dir_all(dir).expect("mkdir");
        }
        std::fs::write(member.join("lib/a.dart"), "").expect("write");
        let register = |folder: &Path, spelled: &Path| {
            let endpoint = Endpoint {
                pid: std::process::id(),
                started: 0,
                folder: spelled.to_path_buf(),
                sdk_root: PathBuf::from("/sdk"),
                sdk_version: "3.13.7".into(),
                socket: PathBuf::new(),
                fault: None,
            };
            std::fs::write(
                endpoints.join(format!("{}.json", key(folder))),
                serde_json::to_vec(&endpoint).expect("serializes"),
            )
            .expect("write");
        };
        let dir = |path: &Path| Aim::Dir(path.to_path_buf());
        assert_eq!(
            serving_folder_in(&endpoints, &[dir(&member)]),
            None,
            "no session"
        );

        register(&workspace, &workspace);
        let spelled = base.join("ws/packages/./member");
        let (folder, aims) = serving_folder_in(
            &endpoints,
            &[dir(&spelled), Aim::File(member.join("lib/a.dart"))],
        )
        .expect("the workspace serves its member");
        assert_eq!(folder, workspace);
        assert_eq!(aims, [dir(&member), Aim::File(member.join("lib/a.dart"))]);
        assert_eq!(
            serving_folder_in(&endpoints, &[dir(&member), dir(&other)]).map(|(f, _)| f),
            Some(workspace.clone()),
            "two members under one session"
        );
        assert_eq!(
            serving_folder_in(&endpoints, &[dir(&member), dir(&base)]),
            None,
            "an aim outside the folder"
        );

        register(&member, &member);
        assert_eq!(
            serving_folder_in(&endpoints, &[dir(&member)]).map(|(f, _)| f),
            Some(member.clone()),
            "the nearest registered ancestor"
        );
        assert_eq!(
            serving_folder_in(&endpoints, &[dir(&member), dir(&other)]).map(|(f, _)| f),
            Some(workspace.clone()),
            "the nearest one holding every aim"
        );

        register(&other, &base.join("elsewhere"));
        assert_eq!(
            serving_folder_in(&endpoints, &[dir(&other)]).map(|(f, _)| f),
            Some(workspace.clone()),
            "an endpoint naming another folder is not this folder's"
        );
        assert_eq!(
            serving_folder_in(&endpoints, &[dir(&base.join("missing"))]),
            None,
            "an aim that does not exist"
        );
    }

    /// Each refusal the user can act on names its step; a sticky input
    /// change asks for the analysis server's restart.
    #[test]
    fn refusals_name_their_next_step() {
        let step = |reason: &str| next_step(reason).unwrap_or_default();
        assert!(step(FIRST_ANALYSIS).starts_with("wait"));
        #[cfg(unix)]
        assert!(step(&proxy::inputs_changed(Path::new("/w/pubspec.yaml"))).starts_with("restart"));
        #[cfg(unix)]
        assert!(step(&proxy::inputs_changed(Path::new(""))).starts_with("restart"));
        assert!(step("the IDE's workspace folders changed").starts_with("restart"));
        assert!(step("the IDE opened 2 workspace folders").starts_with("open one folder"));
        assert!(step("/w/lib/a.dart has unsaved edits in the IDE").starts_with("save"));
        assert!(step("the IDE runs Dart 3.12.2 at /sdk").contains("IDE's SDK"));
        assert!(
            step("Dart 3.14.0-1.0.dev is not a verified line (a pre-release)")
                .contains("3.13 release")
        );
        #[cfg(unix)]
        {
            let link = format!(
                "/w/lib/l is a symbolic link to /o, which holds /o/a.dart: {}",
                proxy::PATHS_DIFFER
            );
            assert_eq!(next_step(&link), None, "a restart keeps the link");
            let folded = format!(
                "/w/lib/a.dart was renamed {}: {}",
                proxy::FOLDED,
                proxy::PATHS_DIFFER
            );
            assert!(step(&folded).starts_with("restart"));
        }
        assert!(step("Dart 3.10.1 is not a verified LSP server").contains("3.11, 3.12 or 3.13"));
        assert!(step("Dart 3.10.1 is not a verified legacy server").contains("3.11, 3.12"));
        // The sidecar's lines are not the proxy's: a 3.11 workspace with
        // plugins is not told to run the IDE on 3.11.
        let sidecar = step(
            "the workspace configures analyzer plugins (Dart 3.11.6 is not a verified SDK line)",
        );
        assert!(
            sidecar.contains("3.12 or 3.13") && !sidecar.contains("3.11"),
            "{sidecar}"
        );
        assert_eq!(
            next_step(
                "the workspace configures analyzer plugins (analysis_server_plugin 0.3.1 on \
                 Dart 3.12.2 is not a verified pair)"
            ),
            None
        );
        assert_eq!(next_step("the workspace configures analyzer plugins"), None);
    }

    /// The first analysis' wait starts once per session: later runs of
    /// the session share its start, a new session (another pid or start
    /// time) starts its own, and no session has none.
    #[cfg(unix)]
    #[test]
    fn the_first_analysis_wait_is_shared_per_session() {
        let endpoints = tempfile::tempdir().expect("endpoints");
        let folder = Path::new("/w");
        let at = |secs| std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs);
        assert_eq!(waiting_since_in(endpoints.path(), folder, at(100)), None);
        let session = |pid| Endpoint {
            pid,
            started: 7,
            folder: folder.to_path_buf(),
            sdk_root: PathBuf::from("/sdk"),
            sdk_version: "3.12.2".into(),
            socket: PathBuf::from("/s"),
            fault: None,
        };
        let register = |endpoint: &Endpoint| {
            std::fs::write(
                endpoints.path().join(format!("{}.json", key(folder))),
                serde_json::to_vec(endpoint).expect("json"),
            )
            .expect("endpoint");
        };
        register(&session(1));
        assert_eq!(
            waiting_since_in(endpoints.path(), folder, at(100)),
            Some(at(100))
        );
        assert_eq!(
            waiting_since_in(endpoints.path(), folder, at(400)),
            Some(at(100)),
            "a later run shares the wait"
        );
        register(&session(2));
        assert_eq!(
            waiting_since_in(endpoints.path(), folder, at(500)),
            Some(at(500)),
            "a new session waits anew"
        );
    }

    #[test]
    fn wire_aims_spell_dir_and_file() {
        let aims = vec![
            WireAim::from(&Aim::Dir(PathBuf::from("/w/lib"))),
            WireAim::from(&Aim::File(PathBuf::from("/w/a.dart"))),
        ];
        assert_eq!(
            serde_json::to_string(&aims).expect("serializes"),
            r#"[{"dir":"/w/lib"},{"file":"/w/a.dart"}]"#
        );
    }
}
