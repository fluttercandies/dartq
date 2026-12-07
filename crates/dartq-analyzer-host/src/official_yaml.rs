//! The `analyzer.official.*` switches the daemon side reads straight from
//! `dartq.yaml` (it cannot depend on the CLI's typed config). The key
//! names live here once; `dartq-commands`' `OfficialConfig` schema is
//! pinned to [`BOOL_KEYS`] by a test there, so a switch added here and not
//! in the schema fails the build instead of making the CLI reject the file.

use std::path::PathBuf;

/// `analyzer.official.library_cache`.
pub const LIBRARY_CACHE: &str = "library_cache";
/// `analyzer.official.answer_records`.
pub const ANSWER_RECORDS: &str = "answer_records";
/// `analyzer.official.plugin_sidecar`.
pub const PLUGIN_SIDECAR: &str = "plugin_sidecar";

/// Every boolean switch read daemon-side.
pub const BOOL_KEYS: [&str; 3] = [LIBRARY_CACHE, ANSWER_RECORDS, PLUGIN_SIDECAR];

/// The user-level and project-level `dartq.yaml` bodies for a daemon
/// founded at `roots`: the global `~/.dartq/dartq.yaml`, and the nearest
/// `dartq.yaml` up from the founding root (the daemon's own cwd is wherever
/// its client spawned it).
pub(crate) fn tier_texts(roots: &[PathBuf]) -> (Option<String>, Option<String>) {
    let global = std::env::home_dir()
        .map(|home| home.join(".dartq").join("dartq.yaml"))
        .and_then(|path| std::fs::read_to_string(path).ok());
    let project = roots.first().and_then(|root| {
        root.ancestors()
            .map(|dir| dir.join("dartq.yaml"))
            .find(|candidate| candidate.is_file())
            .and_then(|path| std::fs::read_to_string(path).ok())
    });
    (global, project)
}

/// `analyzer.official.<key>` as a bool, project over global. An unreadable
/// or non-bool value falls through to the next tier.
pub fn official_bool(global: Option<&str>, project: Option<&str>, key: &str) -> Option<bool> {
    let read = |text: Option<&str>| {
        let value: serde_yaml::Value = serde_yaml::from_str(text?).ok()?;
        value.get("analyzer")?.get("official")?.get(key)?.as_bool()
    };
    read(project).or_else(|| read(global))
}
