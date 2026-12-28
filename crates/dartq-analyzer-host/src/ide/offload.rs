//! Plugin offload: the IDE's analysis server runs without the workspace's
//! analyzer plugins, and the proxy runs them in a plugin sidecar host —
//! the same official `PluginServer` and plugin code the server would
//! spawn, with the daemon's byte store, result cache and host build
//! (`crate::sidecar`), over the IDE's own analysis roots.
//!
//! This file is the protocol-free half: the admission, the host's life
//! (one [`Offload`] per IDE session, serving one admitted plan), the
//! serialized analysis traffic, and the events the session folds back
//! into what the IDE sees. The protocol halves (`lsp`, `lsp_plugins`,
//! `legacy`) merge the plugin rows into the server's diagnostics and its
//! fix and assist answers exactly as the stock server merges a plugin
//! isolate's (`AbstractNotificationManager.recordAnalysisErrors`, 3.12.2).
//!
//! # Why the server's half is unchanged
//!
//! The server reads the context root's options file through its overlay
//! with the `plugins:` section blanked (`admit::blank`: every character
//! but newlines becomes a space, so no line or column moves). The
//! analyzer reads `pluginConfigurations` into the options signature only,
//! `_PluginsOptionsValidator` reports nothing on the admitted forms, and
//! the server composes its plugin isolate from the context root's options
//! at context creation (`ContextManagerImpl._createAnalysisContexts` →
//! `PluginManager.addPluginToContextRoot`): with the section blank it
//! starts none, and every other diagnostic is the one it computes with
//! plugins (the same argument as the daemon's sidecar,
//! [`crate::sidecar`]). The overlay is set before the server first
//! builds its contexts — LSP: right after `initialized`, whose handler
//! awaits the IDE's `workspace/configuration` answer before
//! `_refreshAnalysisRoots`; classic: before the first
//! `analysis.setAnalysisRoots` — and an overlay change never rebuilds
//! contexts (`LspAnalysisServer._afterOverlayChanged` and
//! `LegacyAnalysisServer.updateContent` only `changeFile`). So taking the
//! overlay away is not enough to give the server its plugins back: the
//! fallback also asks it to rebuild its contexts (`dart/reanalyze`,
//! `analysis.reanalyze` → `ContextManager.refresh`), which composes the
//! plugin isolate from the options as on disk.
//!
//! # Why the sidecar's half is the plugin isolate's
//!
//! The stock isolate is a `PluginServer` too; its context roots are the
//! server's contexts with plugins, which for an admitted plan is the one
//! context root of the IDE's root (nested options only inherit the
//! root's). `PluginServer._handleAnalysisSetContextRoots` locates contexts
//! over the roots' paths itself and ignores their `exclude`, and runs per
//! library the `pluginConfigurations` of the file's own options — so the
//! sidecar over the IDE's root computes per file what the isolate
//! computes. What the isolate reports on a file the IDE excluded the
//! server drops (`ResultCollector` under `_isIncluded`); [`Offload::reports`]
//! drops it the same way. Inputs follow the isolate's: the IDE's
//! documents as overlays (`_notifyPluginsOverlayChanged`), disk changes as
//! watch events (`broadcastWatchEvent`), the priority files.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use rustc_hash::FxHashMap as HashMap;
use serde_json::value::RawValue;
use serde_json::{Value, json};

use crate::sidecar::admit::{self, Plan};
use crate::sidecar::build::{self, Failure, Inputs};
use crate::sidecar::host::{Host, Pushed};
use crate::sidecar::{Control, Limits, Live};
use crate::support::Sdk;

/// How long the stock server waits for its plugins' fixes and assists
/// after computing its own: `RequestHandlerMixin.waitForResponses`'
/// default (500 ms), which `edit.getFixes`, `edit.getAssists` and the
/// LSP `PluginCodeActionsProducer` all use.
pub(super) const PLUGIN_WAIT: Duration = Duration::from_millis(500);
/// How often the session's background check looks for disk changes to
/// hand the sidecar: a quiet check over 20,000 files measured 12 ms.
pub(super) const POLL: Duration = Duration::from_secs(1);

/// One plugin list as the host spelled it, per file.
pub(super) type Lists = HashMap<PathBuf, Box<RawValue>>;

/// What the sidecar tells the session.
pub(super) enum Event {
    /// One file's latest plugin list (first host: as it arrives).
    Errors(PathBuf, Box<RawValue>),
    /// A restarted host's first analysis is in: its lists replace all.
    Replace(Lists),
    /// Files that vanished: their plugin lists drop.
    Removed(Vec<PathBuf>),
    /// The host's first analysis answered.
    Ready,
    /// The sidecar cannot serve: give the server its plugins back.
    Fault(String),
}

pub(super) type Events = Arc<dyn Fn(Event) + Send + Sync>;

/// The admitted shape of one IDE root, ready to launch.
#[derive(Clone)]
pub(super) struct Admitted {
    pub plan: Plan,
    pub key: String,
    pub inputs: Inputs,
}

/// Whether the plugins of the IDE's one `root` move to the sidecar:
/// the daemon sidecar's switch and admission over that root, the SDK
/// line and host build the sidecar serves, and no recorded build failure.
pub(super) fn admit(
    root: &Path,
    nested: Option<admit::Nested>,
    sdk: &Sdk,
) -> Result<Option<Admitted>, String> {
    let roots = [root.to_path_buf()];
    crate::sidecar::allowed_for(&roots)?;
    let Some(plan) = admit::admit_with(&roots, nested)? else {
        return Ok(None);
    };
    // The IDE's own copy of the options text is the root's: plugins a
    // root options file takes from an include stay in its server.
    if plan.context != plan.options {
        return Err(format!(
            "{} takes its plugins from an include",
            plan.context.display()
        ));
    }
    let version = sdk.version.to_string();
    if !build::verified_sdk(&version) {
        return Err(format!("Dart {version} is not a verified SDK line"));
    }
    let (key, inputs) = build::key(&plan, sdk)?;
    if let Some(reason) = build::failed(&build::hosts_root(), &key) {
        return Err(format!("host build failed: {reason}"));
    }
    Ok(Some(Admitted { plan, key, inputs }))
}

/// Serialized analysis traffic for the host.
enum Work {
    /// An overlay: the IDE's text, or `None` (read the disk).
    Overlay(PathBuf, Option<String>),
    /// Dart files whose content changed on disk.
    Modified(Vec<PathBuf>),
    /// Dart files that appeared or vanished.
    Moved(Vec<PathBuf>),
    Priority(Vec<PathBuf>),
    /// Answers once every earlier request answered and `pins` were
    /// re-read: the CLI's completion barrier.
    Barrier(Vec<PathBuf>, mpsc::Sender<Result<(), String>>),
}

#[derive(Default)]
struct Phase {
    /// The host's process handle, once its first analysis answered.
    host: Option<Arc<Host>>,
    /// Its artifact's result cache verdict (`build::Artifact::verdict`).
    verdict: Option<String>,
    failed: Option<String>,
}

/// One admitted plan's sidecar for one IDE session.
pub(super) struct Offload {
    pub admitted: Admitted,
    /// The IDE's analysis roots and the folders it excluded, as the
    /// server's notification manager takes them (`setAnalysisRoots`).
    pub included: Vec<PathBuf>,
    excluded: Mutex<Vec<PathBuf>>,
    phase: Mutex<Phase>,
    work: Mutex<mpsc::Sender<Work>>,
    control: Arc<Control>,
    closed: AtomicBool,
    /// The memory booked for the host in the machine-wide ledger.
    lease: Mutex<Option<dartq_toolchain::ledger::Lease>>,
}

impl Offload {
    /// Starts the sidecar: the build (or the landed artifact) and the
    /// first analysis on a thread of its own, then the serialized work.
    /// `fresh` hosts publish their rows as they come; a restart
    /// (`fresh: false`) collects them and replaces the session's all at
    /// once, so nothing the old host found blinks out meanwhile.
    pub(super) fn start(
        admitted: Admitted,
        included: Vec<PathBuf>,
        excluded: Vec<PathBuf>,
        sdk: Sdk,
        fresh: bool,
        events: Events,
    ) -> Arc<Self> {
        let (send, receive) = mpsc::channel();
        let offload = Arc::new(Self {
            admitted,
            included,
            excluded: Mutex::new(excluded),
            phase: Mutex::new(Phase::default()),
            work: Mutex::new(send),
            control: Arc::new(Control::default()),
            closed: AtomicBool::new(false),
            lease: Mutex::new(None),
        });
        let worker = Arc::clone(&offload);
        std::thread::spawn(move || worker.run(&sdk, fresh, &events, &receive));
        offload
    }

    fn run(
        self: &Arc<Self>,
        sdk: &Sdk,
        fresh: bool,
        events: &Events,
        receive: &mpsc::Receiver<Work>,
    ) {
        let staged: Arc<Mutex<Option<Lists>>> =
            Arc::new(Mutex::new((!fresh).then(HashMap::default)));
        let sink = {
            let (events, staged, this) = (
                Arc::clone(events),
                Arc::clone(&staged),
                Arc::downgrade(self),
            );
            Arc::new(move |pushed: Pushed| {
                let Some(this) = this.upgrade() else { return };
                if this.closed.load(Ordering::Acquire) {
                    return;
                }
                match pushed {
                    Pushed::Errors(file, list) => {
                        let path = PathBuf::from(&*file);
                        if !this.reports(&path) {
                            return;
                        }
                        match &mut *staged.lock() {
                            Some(lists) => {
                                lists.insert(path, list);
                            }
                            None => events(Event::Errors(path, list)),
                        }
                    }
                    Pushed::Fault(failure) => this.fail(&events, &failure.to_string()),
                }
            })
        };
        let roots = self.included.clone();
        let live = crate::sidecar::launch(
            &build::hosts_root(),
            &self.admitted.plan,
            &self.admitted.key,
            sdk,
            roots,
            Limits::DEFAULT,
            Some(sink),
            &self.control,
        );
        let mut live = match live {
            Ok(live) => live,
            Err(failure) => return self.fail(events, &failure.to_string()),
        };
        if self.closed.load(Ordering::Acquire) {
            crate::sidecar::host::retire(move || live.host.shutdown());
            return;
        }
        self.book(&live);
        {
            let mut phase = self.phase.lock();
            phase.host = Some(Arc::clone(&live.host));
            phase.verdict = Some(live.verdict.clone());
        }
        if let Some(lists) = staged.lock().take() {
            events(Event::Replace(lists));
        }
        events(Event::Ready);
        while let Ok(first) = receive.recv() {
            if self.closed.load(Ordering::Acquire) {
                break;
            }
            let mut batch = vec![first];
            batch.extend(receive.try_iter());
            if live.external_moved() {
                return self.fail(events, "an input the plugins read changed");
            }
            if let Err(reason) = Self::apply(&live, batch, events) {
                return self.fail(events, &reason);
            }
        }
    }

    /// One batch, coalesced as the host would see it anyway: the last
    /// overlay per file, every disk change, the last priority set; then
    /// the barriers.
    fn apply(live: &Live, batch: Vec<Work>, events: &Events) -> Result<(), String> {
        let mut overlays: HashMap<PathBuf, Option<String>> = HashMap::default();
        let mut modified = BTreeSet::new();
        let mut moved = BTreeSet::new();
        let mut priority = None;
        let mut barriers = Vec::new();
        for work in batch {
            match work {
                Work::Overlay(path, text) => {
                    overlays.insert(path, text);
                }
                Work::Modified(paths) => modified.extend(paths),
                Work::Moved(paths) => moved.extend(paths),
                Work::Priority(paths) => priority = Some(paths),
                Work::Barrier(pins, done) => {
                    modified.extend(pins);
                    barriers.push(done);
                }
            }
        }
        let host = &live.host;
        let fail = |failure: Failure| failure.to_string();
        let result = (|| {
            let overlays: Vec<(PathBuf, Option<String>)> = overlays.into_iter().collect();
            host.update(&overlays).map_err(fail)?;
            let moved: Vec<PathBuf> = moved.into_iter().collect();
            host.moved(&moved).map_err(fail)?;
            let gone: Vec<PathBuf> = moved
                .iter()
                .filter(|path| !path.is_file())
                .cloned()
                .collect();
            if !gone.is_empty() {
                events(Event::Removed(gone));
            }
            let modified: Vec<PathBuf> = modified
                .into_iter()
                .filter(|path| !moved.contains(path))
                .collect();
            host.modified(&modified).map_err(fail)?;
            if let Some(files) = priority {
                host.priority(&files).map_err(fail)?;
            }
            let work = overlays.len() + moved.len() + modified.len();
            host.settle(Limits::DEFAULT.incremental(work)).map_err(fail)
        })();
        for done in barriers {
            let _ = done.send(result.clone());
        }
        result
    }

    fn fail(&self, events: &Events, reason: &str) {
        {
            let mut phase = self.phase.lock();
            if phase.failed.is_some() || self.closed.load(Ordering::Acquire) {
                return;
            }
            phase.failed = Some(reason.to_owned());
        }
        self.stop();
        events(Event::Fault(reason.to_owned()));
    }

    /// Books the host's memory in the machine-wide ledger: no slot and
    /// no wait — the IDE session runs whatever the gate says, as the
    /// stock plugin isolate would — but every other admission sees it.
    fn book(&self, live: &Live) {
        let key = format!("ide-plugin-host:{}", &self.admitted.key[..16]);
        let face = dartq_toolchain::ledger::Face::AnalysisServer;
        let (bytes, sized) = dartq_toolchain::ledger::sizing(&key, face);
        *self.lease.lock() = dartq_toolchain::ledger::book(dartq_toolchain::ledger::Request {
            face,
            label: "IDE plugin sidecar".into(),
            bytes,
            pid: Some(live.host.pid()),
            release: None,
            slot: false,
            cap: 0,
            sized,
            peak_key: Some(key),
            source_bytes: None,
        });
    }

    /// Stops the host and anything in flight; the session's work for it
    /// is dropped.
    pub(super) fn stop(&self) {
        self.closed.store(true, Ordering::Release);
        self.control.cancel();
        let host = self.phase.lock().host.take();
        if let Some(host) = host {
            let key = format!("ide-plugin-host:{}", &self.admitted.key[..16]);
            if let Some(lease) = self.lease.lock().as_mut() {
                lease.record_peak(&key, host.peak());
            }
            crate::sidecar::host::retire(move || host.shutdown());
        }
        *self.lease.lock() = None;
        // Wakes the worker so it notices the close.
        let _ = self.work.lock().send(Work::Priority(Vec::new()));
    }

    /// The host, once its first analysis answered, unless it failed.
    pub(super) fn host(&self) -> Option<Arc<Host>> {
        let phase = self.phase.lock();
        if phase.failed.is_some() {
            return None;
        }
        phase.host.clone()
    }

    /// The host's result cache: its verdict and the libraries it served
    /// and analyzed so far — `None` before the first analysis answered.
    pub(super) fn result_cache(&self) -> Option<(String, u64, u64)> {
        let phase = self.phase.lock();
        let (served, analyzed) = phase.host.as_ref()?.totals();
        Some((phase.verdict.clone()?, served, analyzed))
    }

    pub(super) fn failed(&self) -> Option<String> {
        self.phase.lock().failed.clone()
    }

    pub(super) fn ready(&self) -> bool {
        self.host().is_some()
    }

    fn send(&self, work: Work) {
        if !self.closed.load(Ordering::Acquire) {
            let _ = self.work.lock().send(work);
        }
    }

    pub(super) fn overlay(&self, path: PathBuf, text: Option<String>) {
        if path.extension().is_some_and(|ext| ext == "dart") || path == self.admitted.plan.options {
            self.send(Work::Overlay(path, text));
        }
    }

    pub(super) fn modified(&self, paths: Vec<PathBuf>) {
        if !paths.is_empty() {
            self.send(Work::Modified(paths));
        }
    }

    pub(super) fn moved(&self, paths: Vec<PathBuf>) {
        if !paths.is_empty() {
            self.send(Work::Moved(paths));
        }
    }

    pub(super) fn priority(&self, paths: Vec<PathBuf>) {
        self.send(Work::Priority(paths));
    }

    /// Waits until the host answered every request sent before, with
    /// `pins` re-read from disk, and settled ([`Host::settle`]: a no-op on
    /// 0.3.14, whose responses follow every push the work caused;
    /// `dartq.settle` on 0.3.26) — so the lists then are complete.
    pub(super) fn barrier(&self, pins: Vec<PathBuf>, deadline: Instant) -> Result<(), String> {
        if !self.ready() {
            return Err(self.failed().map_or_else(
                || "the plugin sidecar has not finished its first analysis".to_owned(),
                |reason| format!("the plugin sidecar failed: {reason}"),
            ));
        }
        let (done, wait) = mpsc::channel();
        self.send(Work::Barrier(pins, done));
        wait.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .map_err(|_| "the plugin sidecar did not settle in time".to_owned())?
    }

    pub(super) fn excluded(&self) -> Vec<PathBuf> {
        self.excluded.lock().clone()
    }

    /// The IDE's exclusions as the server resolved them (LSP: the
    /// configuration's `analysisExcludedFolders`, known after the roots).
    pub(super) fn set_excluded(&self, excluded: Vec<PathBuf>) {
        *self.excluded.lock() = excluded;
    }

    /// Whether the server would pass a plugin list for `path` to the IDE:
    /// `AbstractNotificationManager._isIncluded` — within an included
    /// root (or one), and not within an excluded one.
    pub(super) fn reports(&self, path: &Path) -> bool {
        self.included.iter().any(|root| path.starts_with(root))
            && !self
                .excluded
                .lock()
                .iter()
                .any(|dir| path.starts_with(dir) && path != dir)
    }

    /// The host's fixes or assists for one request, within
    /// `bound`: `edit.getFixes {file, offset}` or `edit.getAssists {file,
    /// offset, length}`. A failure or timeout is no result, as
    /// `waitForResponses` drops it.
    pub(super) fn ask(host: &Host, method: &str, params: Value, bound: Duration) -> Option<Value> {
        host.request(method, params, bound).ok()
    }

    /// `edit.getFixes` params.
    pub(super) fn fixes_params(path: &Path, offset: u32) -> Value {
        json!({"file": path.display().to_string(), "offset": offset})
    }

    /// `edit.getAssists` params.
    pub(super) fn assists_params(path: &Path, offset: u32, length: u32) -> Value {
        json!({"file": path.display().to_string(), "offset": offset, "length": length})
    }
}

impl Drop for Offload {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
impl Offload {
    /// An offload of `options` that launches nothing: its work goes
    /// nowhere, it is never ready.
    pub(super) fn idle(options: &Path, included: &[&str], excluded: &[&str]) -> Arc<Self> {
        let (send, _) = mpsc::channel();
        Arc::new(Self {
            admitted: Admitted {
                plan: Plan {
                    options: options.to_path_buf(),
                    context: options.to_path_buf(),
                    overlay: String::new(),
                    plugins: Vec::new(),
                },
                key: "0".repeat(64),
                inputs: Inputs::default(),
            },
            included: included.iter().map(PathBuf::from).collect(),
            excluded: Mutex::new(excluded.iter().map(PathBuf::from).collect()),
            phase: Mutex::new(Phase::default()),
            work: Mutex::new(send),
            control: Arc::new(Control::default()),
            closed: AtomicBool::new(false),
            lease: Mutex::new(None),
        })
    }
}

/// The server's copy of an options text: its top-level `plugins:`
/// section blanked (`admit::blank`), or the text itself when it has none
/// (nothing for the server to run); `None` when there are several.
pub(super) fn blanked(text: &str) -> Option<String> {
    let heads = text
        .split_inclusive('\n')
        .filter(|line| {
            line.strip_prefix("plugins:").is_some_and(|rest| {
                rest.is_empty() || rest.starts_with([' ', '\t', '\r', '\n', '#'])
            })
        })
        .count();
    match heads {
        0 => Some(text.to_owned()),
        _ => admit::blank(text, "plugins"),
    }
}

/// One plugin list's rows, every file a path.
pub(super) fn rows(path: &Path, list: &RawValue) -> Result<Vec<crate::report::Row>, String> {
    let file: Arc<str> = path.to_str().ok_or("a path that is not UTF-8")?.into();
    let mut rows: Vec<crate::report::Row> = serde_json::from_str(list.get())
        .map_err(|error| format!("unreadable plugin rows for {}: {error}", path.display()))?;
    for row in &mut rows {
        row.location.file = Arc::clone(&file);
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The server's `_isIncluded`: under an included root, not strictly
    /// under an excluded folder.
    #[test]
    fn reports_follow_the_ides_roots() {
        let offload = Offload::idle(Path::new("/w/analysis_options.yaml"), &["/w"], &["/w/gen"]);
        assert!(offload.reports(Path::new("/w/lib/a.dart")));
        assert!(!offload.reports(Path::new("/w/gen/a.dart")));
        assert!(offload.reports(Path::new("/w/gen")), "the folder itself");
        assert!(!offload.reports(Path::new("/v/a.dart")));
        offload.set_excluded(Vec::new());
        assert!(offload.reports(Path::new("/w/gen/a.dart")));
    }

    #[test]
    fn plugin_lists_become_rows_under_their_path() {
        let list = serde_json::value::RawValue::from_string(
            r#"[{"severity":"INFO","type":"LINT","location":{"file":"/elsewhere","offset":1,"length":2,"startLine":1,"startColumn":2,"endLine":1,"endColumn":4},"message":"m","code":"c","hasFix":true}]"#.into(),
        )
        .expect("raw");
        let rows = rows(Path::new("/w/a.dart"), &list).expect("rows");
        assert_eq!(&*rows[0].location.file, "/w/a.dart");
        assert_eq!(rows[0].code, "c");
    }
}
