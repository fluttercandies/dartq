//! The plugin sidecar: a workspace's analyzer plugins computed by a
//! dartq-hosted official `PluginServer` over the analysis roots, beside
//! a main server whose options overlay switched them off.
//!
//! Why: the main server's plugin isolate gets the pub workspace root as
//! its only context root, so the plugins resolve and lint the whole
//! workspace for any aim, with no byte store — on a 20k-library monorepo
//! a one-package `dart analyze` spends ~300 s there, against ~20 s for the
//! server's own diagnostics. The sidecar host runs the same upstream
//! `PluginServer` and the same plugin code over the roots alone, with a
//! file byte store, and stays up across file additions and deletions
//! (watch events) where the main server restarts.
//!
//! Correctness is the admission's ([`admit`]): only the proven options
//! shape runs here, and every refusal, build failure or host fault runs
//! the main server with its plugins — `dart analyze`'s own path — with
//! the reason on the `--stats` line.

pub(crate) mod admit;
pub(crate) mod build;
mod host;

use std::path::{Path, PathBuf};
use std::thread::JoinHandle;

use serde::Deserialize;

use self::admit::Plan;
use self::host::Host;
use crate::server::Server;
use crate::snapshot::Diff;
use crate::support::Sdk;

/// The switch's environment variable (`0` off, `1` on), read by the
/// client and carried in the spec.
pub const ENV: &str = "DARTQ_PLUGIN_SIDECAR";

/// The main server's overlay for an admitted workspace: the options file
/// with its `plugins:` section blanked.
pub(crate) struct Overlay {
    pub path: PathBuf,
    pub text: String,
}

/// One server start's mode.
#[derive(Clone)]
enum Decision {
    /// No plugins configured: nothing for the sidecar, no stats line.
    Idle,
    /// The main server runs the plugins itself, for this reason.
    Main(String),
    /// The sidecar runs them under the host of `key`.
    Host { plan: Plan, key: String },
}

/// A running host and the facts it was started for — a later start may
/// reuse it only over the same key, roots and options file.
struct Live {
    key: String,
    roots: Vec<PathBuf>,
    options: PathBuf,
    host: Host,
}

pub(crate) struct Sidecar {
    /// `Err(reason)` when the switch or the daemon's posture rules the
    /// sidecar out.
    allowed: Result<(), String>,
    /// This ask's decision, computed once (the record probe and the
    /// server start share it).
    decision: Option<Decision>,
    /// The host key that faulted this daemon life, with the fault: its
    /// starts run the main server's plugins until the key moves.
    failed: Option<(String, String)>,
    live: Option<Live>,
    /// The host work in flight: a build and first analysis, or an
    /// incremental hand-off. It owns the host while it runs.
    job: Option<JoinHandle<Result<Live, String>>>,
    /// The key the current main server's overlay serves (`None`: the
    /// main server runs the plugins, or none are configured).
    serving: Option<String>,
    /// The last decision's stats line.
    status: Option<String>,
}

impl Sidecar {
    pub(crate) fn new(allowed: Result<(), String>) -> Self {
        Self {
            allowed,
            decision: None,
            failed: None,
            live: None,
            job: None,
            serving: None,
            status: None,
        }
    }

    /// Forgets the cached decision: each ask decides against the tree as
    /// it is.
    pub(crate) fn reset(&mut self) {
        self.decision = None;
    }

    fn decide(&mut self, roots: &[PathBuf], sdk: &Sdk) -> Decision {
        if let Some(decision) = &self.decision {
            return decision.clone();
        }
        let decision = match &self.allowed {
            Err(reason) => Decision::Main(reason.clone()),
            Ok(()) => self.admit(roots, sdk),
        };
        self.decision = Some(decision.clone());
        decision
    }

    fn admit(&self, roots: &[PathBuf], sdk: &Sdk) -> Decision {
        let plan = match admit::admit(roots) {
            Ok(None) => return Decision::Idle,
            Ok(Some(plan)) => plan,
            Err(reason) => return Decision::Main(reason),
        };
        let version = sdk.version.to_string();
        if !build::verified_sdk(&version) {
            return Decision::Main(format!("Dart {version} is not a verified SDK line"));
        }
        let key = match build::key(&plan, sdk) {
            Ok(key) => key,
            Err(reason) => return Decision::Main(reason),
        };
        if let Some((failed, reason)) = &self.failed
            && *failed == key
        {
            return Decision::Main(format!("host faulted earlier: {reason}"));
        }
        if let Some(reason) = build::failed(&key) {
            return Decision::Main(format!("host build failed: {reason}"));
        }
        Decision::Host { plan, key }
    }

    /// The answered-turn record tag of the mode the next start would take.
    pub(crate) fn predicted_tag(&mut self, roots: &[PathBuf], sdk: &Sdk) -> Vec<u8> {
        match self.decide(roots, sdk) {
            Decision::Host { key, .. } => tag(Some(&key)),
            _ => tag(None),
        }
    }

    /// Whether the current main server runs under the sidecar's overlay.
    pub(crate) fn serving(&self) -> bool {
        self.serving.is_some()
    }

    /// The record tag of the mode the current main server serves.
    pub(crate) fn served_tag(&self) -> Vec<u8> {
        tag(self.serving.as_deref())
    }

    /// Decides the mode of a main-server start over `roots` and sets the
    /// host going in the background: a live host of the same key absorbs
    /// `diff` (moves as watch events, edits as overlays), anything else
    /// builds and starts one. Returns the overlay the main server starts
    /// under; `None` runs the plugins in the main server.
    pub(crate) fn begin(&mut self, roots: &[PathBuf], sdk: &Sdk, diff: &Diff) -> Option<Overlay> {
        let _ = self.join();
        let (plan, key) = match self.decide(roots, sdk) {
            Decision::Idle => {
                self.stop();
                self.status = None;
                return None;
            }
            Decision::Main(reason) => {
                self.stop();
                self.status = Some(format!("off ({reason})"));
                return None;
            }
            Decision::Host { plan, key } => (plan, key),
        };
        let included = crate::server::analysis_included(roots);
        let reuse = match self.live.take() {
            Some(live)
                if live.key == key
                    && live.roots == included
                    && live.options == plan.options
                    && !diff.inputs =>
            {
                Some(live)
            }
            Some(live) => {
                live.host.shutdown();
                None
            }
            None => None,
        };
        let job = match reuse {
            Some(mut live) => {
                let mut moved = diff.moved.clone();
                moved.sort();
                moved.dedup();
                let overlays = crate::server::read_overlays(&diff.changed);
                std::thread::spawn(move || {
                    live.host.moved(&moved)?;
                    live.host.update(&overlays)?;
                    Ok(live)
                })
            }
            None => {
                let (plan, key, sdk) = (plan.clone(), key.clone(), sdk.clone());
                std::thread::spawn(move || {
                    let exe = build::ensure(&plan, &sdk, &key)?;
                    let dir = exe.parent().and_then(Path::parent).expect("<key>/bin/host");
                    build::touch(dir);
                    let host = Host::start(
                        &exe,
                        &dir.join("byte-store"),
                        &sdk.root,
                        &included,
                        &plan.options,
                    )?;
                    Ok(Live {
                        key,
                        roots: included,
                        options: plan.options,
                        host,
                    })
                })
            }
        };
        self.job = Some(job);
        self.status = Some(format!("on (host {})", &key[..8]));
        self.serving = Some(key);
        Some(Overlay {
            path: plan.options,
            text: plan.overlay,
        })
    }

    /// Hands the main server's incremental edit to the live host, in the
    /// background. Nothing when the main server runs the plugins.
    pub(crate) fn edit(&mut self, overlays: &[(PathBuf, Option<String>)]) {
        if self.serving.is_none() {
            return;
        }
        let Some(mut live) = self.live.take() else {
            return;
        };
        let overlays = overlays.to_vec();
        self.job = Some(std::thread::spawn(move || {
            live.host.update(&overlays)?;
            Ok(live)
        }));
    }

    /// Waits for the host work in flight and merges its rows into
    /// `server`: every file when `full` (a main server that just started),
    /// else the files the work pushed. `Err` is a host that cannot answer
    /// — the key is marked failed for this daemon life and the caller
    /// restarts the main server with its plugins.
    pub(crate) fn settle(&mut self, server: &Server, full: bool) -> Result<(), String> {
        self.join()?;
        if self.serving.is_none() {
            return Ok(());
        }
        let Some(live) = &self.live else {
            return Err(self.fail("the plugin host is gone".into()));
        };
        server.merge_plugin_rows(if full {
            live.host.all()
        } else {
            live.host.drain()
        });
        Ok(())
    }

    /// Marks the serving key failed for this daemon life: its starts run
    /// the main server's plugins until the key moves.
    fn fail(&mut self, reason: String) -> String {
        if let Some(key) = self.serving.take() {
            self.failed = Some((key, reason.clone()));
        }
        self.decision = None;
        self.status = Some(format!("off (host failed: {reason})"));
        reason
    }

    /// Joins the job in flight; a failed one marks its key and leaves no
    /// host.
    fn join(&mut self) -> Result<(), String> {
        let Some(job) = self.job.take() else {
            return Ok(());
        };
        let result = job
            .join()
            .unwrap_or_else(|_| Err("the plugin host job panicked".into()));
        match result {
            Ok(live) => {
                self.live = Some(live);
                Ok(())
            }
            Err(reason) => Err(self.fail(reason)),
        }
    }

    /// Stops the host and any work in flight.
    pub(crate) fn stop(&mut self) {
        if let Some(job) = self.job.take()
            && let Ok(Ok(live)) = job.join()
        {
            live.host.shutdown();
        }
        if let Some(live) = self.live.take() {
            live.host.shutdown();
        }
        self.serving = None;
    }

    /// The `--stats` line's tail: `on (host <key>)` or `off (<reason>)`;
    /// `None` when no plugins are configured.
    pub(crate) fn status(&self) -> Option<String> {
        self.status.clone()
    }

    /// The live host's sampled peak RSS.
    pub(crate) fn peak(&self) -> u64 {
        self.live.as_ref().map_or(0, |live| live.host.peak())
    }

    /// The live host's pid, for the daemon's event lines.
    pub(crate) fn pid(&self) -> Option<u32> {
        self.live.as_ref().map(|live| live.host.pid())
    }
}

fn tag(key: Option<&str>) -> Vec<u8> {
    match key {
        Some(key) => format!("sidecar:{key}").into_bytes(),
        None => b"main".to_vec(),
    }
}

/// The switch: the spec's override (the client's `DARTQ_PLUGIN_SIDECAR`)
/// over `analyzer.official.plugin_sidecar` in the project's dartq.yaml,
/// then the global one, default on.
pub(crate) fn allowed(spec: &crate::Spec) -> Result<(), String> {
    let global = std::env::home_dir()
        .map(|home| home.join(".dartq").join("dartq.yaml"))
        .and_then(|path| std::fs::read_to_string(path).ok());
    let project = spec.roots.first().and_then(|root| {
        root.ancestors()
            .map(|dir| dir.join("dartq.yaml"))
            .find(|candidate| candidate.is_file())
            .and_then(|path| std::fs::read_to_string(path).ok())
    });
    allowed_with(spec.plugin_sidecar, global.as_deref(), project.as_deref())
}

fn allowed_with(
    env: Option<bool>,
    global: Option<&str>,
    project: Option<&str>,
) -> Result<(), String> {
    if let Some(on) = env {
        return if on { Ok(()) } else { Err(format!("{ENV}=0")) };
    }
    let yaml = |text: Option<&str>| {
        #[derive(Deserialize)]
        struct File {
            analyzer: Option<Analyzer>,
        }
        #[derive(Deserialize)]
        struct Analyzer {
            official: Option<Official>,
        }
        #[derive(Deserialize)]
        struct Official {
            plugin_sidecar: Option<bool>,
        }
        serde_yaml::from_str::<File>(text?)
            .ok()?
            .analyzer?
            .official?
            .plugin_sidecar
    };
    match yaml(project).or_else(|| yaml(global)) {
        Some(false) => Err("analyzer.official.plugin_sidecar: false".into()),
        _ => Ok(()),
    }
}

/// The package config entry of `name`: its root directory and its
/// `packageUri` (`lib/` by convention). A relative `rootUri` resolves
/// against the config file's directory.
pub(crate) fn package_root(config: &Path, name: &str) -> Option<(PathBuf, String)> {
    #[derive(Deserialize)]
    struct Config {
        packages: Vec<Package>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Package {
        name: String,
        root_uri: String,
        #[serde(default)]
        package_uri: String,
    }
    let config_text = std::fs::read(config).ok()?;
    let parsed: Config = serde_json::from_slice(&config_text).ok()?;
    let package = parsed
        .packages
        .into_iter()
        .find(|package| package.name == name)?;
    let root = match package.root_uri.strip_prefix("file://") {
        Some(absolute) => PathBuf::from(percent_decode(absolute)?),
        None => admit::normalize(&config.parent()?.join(percent_decode(&package.root_uri)?)),
    };
    Some((root, package.package_uri))
}

fn percent_decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = text.get(index + 1..index + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn tree_rss(pid: u32) -> u64 {
    dartq_toolchain::proc::tree_rss_bytes(pid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_switch_tiers_env_over_project_over_global() {
        let off = "analyzer:\n  official:\n    plugin_sidecar: false\n";
        let on = "analyzer:\n  official:\n    plugin_sidecar: true\n";
        assert_eq!(allowed_with(None, None, None), Ok(()));
        assert!(allowed_with(Some(false), None, Some(on)).is_err());
        assert_eq!(allowed_with(Some(true), Some(off), Some(off)), Ok(()));
        assert!(allowed_with(None, Some(off), None).is_err());
        assert_eq!(allowed_with(None, Some(off), Some(on)), Ok(()));
        assert!(allowed_with(None, None, Some(off)).is_err());
        assert_eq!(allowed_with(None, Some("not: [yaml"), None), Ok(()));
    }

    #[test]
    fn package_roots_resolve_absolute_and_relative_uris() {
        let dir = tempfile::tempdir().expect("tempdir");
        let tool = dir.path().join(".dart_tool");
        std::fs::create_dir_all(&tool).expect("mkdir");
        let config = tool.join("package_config.json");
        std::fs::write(
            &config,
            r#"{"configVersion":2,"packages":[
                {"name":"a","rootUri":"file:///p/a%20b-1.0","packageUri":"lib/"},
                {"name":"b","rootUri":"../packages/b","packageUri":"lib/"}]}"#,
        )
        .expect("write");
        assert_eq!(
            package_root(&config, "a"),
            Some((PathBuf::from("/p/a b-1.0"), "lib/".into()))
        );
        assert_eq!(
            package_root(&config, "b"),
            Some((dir.path().join("packages/b"), "lib/".into()))
        );
        assert_eq!(package_root(&config, "c"), None);
    }

    /// Sidecar and main-server answers never share a record: the tags
    /// differ by mode and by host key.
    #[test]
    fn record_tags_separate_modes_and_keys() {
        assert_ne!(tag(None), tag(Some("k1")));
        assert_ne!(tag(Some("k1")), tag(Some("k2")));
    }

    /// The fallback decisions: a switch that rules the sidecar out, an
    /// unverified SDK line, and a host key that faulted this daemon life
    /// all run the main server's plugins, each with its reason; a key
    /// that moved past the fault runs the sidecar again.
    #[test]
    fn faults_and_switches_fall_back_to_the_main_servers_plugins() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("canonical");
        std::fs::write(
            root.join("analysis_options.yaml"),
            "plugins:\n  p: ^1.0.0\n",
        )
        .expect("write");
        let sdk_root = root.join("sdk");
        std::fs::create_dir_all(&sdk_root).expect("mkdir");
        std::fs::write(sdk_root.join("version"), "3.12.2\n").expect("write");
        let sdk = |version: &str| Sdk {
            root: sdk_root.clone(),
            version: crate::support::Version::parse(version).expect("version"),
        };
        let roots = [root.clone()];
        let main = |decision: Decision| match decision {
            Decision::Main(reason) => reason,
            Decision::Idle => panic!("idle"),
            Decision::Host { .. } => panic!("host"),
        };

        let mut off = Sidecar::new(Err("DARTQ_PLUGIN_SIDECAR=0".into()));
        assert_eq!(
            main(off.decide(&roots, &sdk("3.12.2"))),
            "DARTQ_PLUGIN_SIDECAR=0"
        );

        let mut sidecar = Sidecar::new(Ok(()));
        assert!(main(sidecar.decide(&roots, &sdk("3.13.0"))).contains("not a verified SDK line"));
        sidecar.reset();
        let Decision::Host { key, .. } = sidecar.decide(&roots, &sdk("3.12.2")) else {
            panic!("the admitted shape runs the host");
        };
        sidecar.serving = Some(key.clone());
        assert_eq!(sidecar.fail("boom".into()), "boom");
        assert_eq!(sidecar.status().as_deref(), Some("off (host failed: boom)"));
        assert!(!sidecar.serving());
        assert!(
            main(sidecar.decide(&roots, &sdk("3.12.2"))).contains("host faulted earlier: boom")
        );
        // New build inputs are a new key: the fault no longer applies.
        std::fs::write(
            root.join("analysis_options.yaml"),
            "plugins:\n  p: ^2.0.0\n",
        )
        .expect("write");
        sidecar.reset();
        assert!(matches!(
            sidecar.decide(&roots, &sdk("3.12.2")),
            Decision::Host { key: moved, .. } if moved != key
        ));
    }
}
