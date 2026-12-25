//! `dartq compat` (alias `compatibility`) — the compat face: the same workspace
//! analyzed under several SDK roots, aggregated into a per-axis ✓/✗ matrix.
//!
//! The matrix mechanics (one axis = one SDK context, sequential axes over
//! one package discovery, axis failure isolation) and the report assembly
//! live in [`dartq_commands::compat`] — the one implementation the daemon's
//! `dartq/compat` shares. This binary adds argument parsing, the axis-root
//! resolution (explicit `--sdk-root` roots, then the `dartq.yaml` contexts
//! — all declared ones by default, the `--context` labels' subset when
//! given — through [`dartq_commands::config::compat_axis_roots`], falling
//! back to `$DART_SDK` when nothing declared any axis), the tier mapping,
//! and the format axis.
//!
//! Output is the frozen JSON contract (`schema_version: 1`): the queried
//! file plus the matrix in axis order (CLI flags first, then contexts in
//! file order), schema-valid at birth (the shared core's shaper validates
//! against `Domain::Compat`). Contexts add rows, never row fields. The
//! axis verdict rule and the `first_failure` ordering live in
//! `dartq_ai::compatibility`.
//!
//! Exit codes follow the query faces: 0 on a successful query —
//! incompatible axes are the answer's data, not a failure — 64 usage, 4
//! internal.

#![allow(clippy::semicolon_if_nothing_returned)]
use std::io::{self, BufWriter, Write};
use std::path::PathBuf;

use clap::Args;

use dartq_commands::compat::{CompatError, at_verbosity, compat as query_compat, to_json};
use dartq_commands::config::{ConfigError, compat_axis_roots};

use crate::Verbosity;
use crate::exit;

#[derive(Args)]
pub(crate) struct CompatArgs {
    /// The queried file — the matrix's subject; must be an analyzed `.dart`
    /// file of the workspace. A relative path resolves against the working
    /// directory, or against DIR when it names no file there.
    pub(crate) path: PathBuf,
    /// Package directory holding pubspec.yaml and
    /// `.dart_tool/package_config.json`; defaults to the current directory.
    #[arg(default_value = ".")]
    pub(crate) dir: PathBuf,
    /// Dart SDK root, one matrix axis each; repeatable. Defaults to
    /// `$DART_SDK` (the single default axis).
    #[arg(long = "sdk-root")]
    pub(crate) sdk_roots: Vec<PathBuf>,
    /// A dartq.yaml context label, one matrix axis each; repeatable.
    /// Empty selects every declared context; unknown labels are usage
    /// errors. Needs a dartq.yaml at the workspace root.
    #[arg(long = "context")]
    pub(crate) contexts: Vec<String>,
    /// Matrix detail tier (`-v`/`--verbosity minimal|compact|full`):
    /// `minimal` keeps the verdict + axis identity (`sdk`/`compatible`) and
    /// drops the evidence rows (`first_failure`/`error` — one compact run
    /// away); `compact` is the frozen row shape; `full` equals `compact`
    /// (the canonical tables list no compat-only extras). Default
    /// `compact`: the default run's bytes are unchanged.
    #[arg(short = 'v', long, value_enum, default_value_t = Verbosity::Compact)]
    pub(crate) verbosity: Verbosity,
    /// Output format: `lon` (the default) or `json` (the frozen report,
    /// both the same value), or `text` (the indented report).
    #[arg(long, value_enum, default_value_t = crate::OutputFormat::Lon)]
    pub(crate) format: crate::OutputFormat,
}

/// Crash tier like the other query faces: a panic aborts with exit 4 and
/// stdout kept empty, because [`run`] writes only after the query fully
/// succeeded.
pub(crate) fn run_entry(args: &CompatArgs) -> u8 {
    let outcome = crate::crash_tier(|| run(args, &mut BufWriter::new(io::stdout())));
    let Ok(code) = outcome else {
        eprintln!("dartq: internal error: analysis panicked");
        return exit::INTERNAL_ERROR;
    };
    code
}

fn run(args: &CompatArgs, out: &mut impl Write) -> u8 {
    let axes = match compat_axis_roots(&args.dir, &args.sdk_roots, &args.contexts) {
        Ok(axes) => axes,
        Err(ConfigError::Invalid(message)) => {
            eprintln!("error: {message}");
            return exit::USAGE;
        }
        Err(ConfigError::Io(error)) => {
            eprintln!("dartq: internal error: {error}");
            return exit::INTERNAL_ERROR;
        }
    };
    let roots = if axes.is_empty() {
        match dart_sdk_fallback() {
            Some(roots) => roots,
            None => return exit::USAGE,
        }
    } else {
        axes
    };
    // One slot for the whole invocation: the axes' engines run in turn.
    let _slot = match crate::engine_gate(&args.dir) {
        Ok(slot) => slot,
        Err(code) => return code,
    };
    let target = match crate::face_target(&args.path, &args.dir) {
        Ok(target) => target,
        Err(message) => {
            eprintln!("error: {message}");
            return exit::USAGE;
        }
    };
    let (report, notices) = match query_compat(&args.dir, &target, &roots) {
        Ok(faces) => faces,
        Err(CompatError::Usage(message)) => {
            eprintln!("error: {message}");
            return exit::USAGE;
        }
        Err(CompatError::Internal(message)) => {
            eprintln!("dartq: internal error: {message}");
            return exit::INTERNAL_ERROR;
        }
    };
    // The canonical tier cut (minimal drops the evidence rows) rides the
    // shared core's shapers — the cut on the typed report, then the
    // validate-at-birth serialization — the one implementation the
    // daemon's answer mirrors.
    let report = to_json(&at_verbosity(report, args.verbosity.into_commands()));
    // The axes' version-skew degrade notices (#1311) on stderr ahead of the
    // report — the JSON on stdout stays the whole data contract.
    for line in &notices {
        eprintln!("{line}");
    }

    let written = match args.format {
        crate::OutputFormat::Json => out
            .write_all(
                serde_json::to_string(&report)
                    .expect("the validated report serializes")
                    .as_bytes(),
            )
            .and_then(|()| out.write_all(b"\n")),
        crate::OutputFormat::Lon => crate::output::write_lon(out, &report),
        crate::OutputFormat::Text => crate::output::write_text_value(out, &report),
    }
    .and_then(|()| out.flush());
    if let Err(error) = written {
        eprintln!("dartq: internal error: writing the compat report failed: {error}");
        return exit::INTERNAL_ERROR;
    }
    exit::CLEAN
}

/// The single default axis when neither the flags nor dartq.yaml declared
/// any: `$DART_SDK`, else the usage-tier error (the pre-config behavior,
/// byte-identical). `None` is the usage tier (the message is already
/// printed), mirroring the other engine faces' SDK resolution.
fn dart_sdk_fallback() -> Option<Vec<PathBuf>> {
    match std::env::var_os("DART_SDK") {
        Some(root) if !root.is_empty() => Some(vec![PathBuf::from(root)]),
        _ => {
            eprintln!("error: no Dart SDK root (pass --sdk-root PATH or set DART_SDK)");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// The fixture shape of the impact face's tests: a real package
    /// directory with stub SDKs (`version` + `lib/libraries.json` +
    /// `lib/_internal/allowed_experiments.json` are all
    /// `dartq_sdk::SdkSnapshot::load` needs) and one lib file whose
    /// `variance`-gated `<in T>` modifier resolves cleanly only under the
    /// SDK whose `allowed_experiments.json` grants package `fixture` the
    /// experiment (the `dart:` library table is the generated oracle-pinned
    /// flat face — axis-independent — so the per-package whitelist is the
    /// surviving per-axis lever; `variance` has no
    /// `experimentalReleaseVersion`, so the grant applies only at the
    /// current language version, pinned to 3.13 by `package_config.json`).
    fn fixture(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("dq_cli_compat_{tag}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let write = |relative: &str, content: &str| {
            let path = root.join(relative);
            fs::create_dir_all(path.parent().expect("parent")).expect("dir");
            fs::write(path, content).expect("file");
        };
        write(
            "pubspec.yaml",
            "name: fixture\nversion: 0.1.0\nenvironment:\n  sdk: ^3.5.0\n",
        );
        write(
            "pubspec.lock",
            "packages: {}\nsdks:\n  dart: \">=3.5.0 <4.0.0\"\n",
        );
        write(
            ".dart_tool/package_config.json",
            // The pub-writer shape: pub always emits `packageUri: "lib/"`
            // (upstream pub source, lib/src/entrypoint.dart:511) — without
            // it the reader contract anchors the source root at the
            // package root itself (package_config_json.dart:152).
            r#"{"configVersion": 2, "packages": [{"name": "fixture", "rootUri": "../", "packageUri": "lib/", "languageVersion": "3.13"}], "generator": "pub"}"#,
        );
        // The grant-carrying SDK (the compatible axis).
        write("sdks/new/version", "3.13.1\n");
        write(
            "sdks/new/lib/libraries.json",
            r#"{"vm": {"libraries": {"core": {"uri": "core/core.dart"}, "async": {"uri": "async/async.dart"}}}}"#,
        );
        write("sdks/new/lib/async/async.dart", "library dart.async;\n");
        // The grant-less SDK (the incompatible axis): `class Foo<in T>`
        // codes `experiment_not_enabled_off_by_default` at the modifier.
        write("sdks/old/version", "3.5.0\n");
        write(
            "sdks/old/lib/libraries.json",
            r#"{"vm": {"libraries": {"core": {"uri": "core/core.dart"}}}}"#,
        );
        // The broken SDK root (the isolated axis): exists, but no `version`.
        fs::create_dir_all(root.join("sdks/broken")).expect("dir");
        write(
            "sdks/new/lib/_internal/allowed_experiments.json",
            r#"{"version": 1, "experimentSets": {"grants": ["variance"]}, "sdk": {"default": {"experimentSet": "grants"}}, "packages": {"fixture": {"experimentSet": "grants"}}}"#,
        );
        write(
            "sdks/old/lib/_internal/allowed_experiments.json",
            r#"{"version": 1, "experimentSets": {"sdkExperiments": []}, "sdk": {"default": {"experimentSet": "sdkExperiments"}}, "packages": {}}"#,
        );
        write("lib/a.dart", "class Foo<in T> {}\n");
        root
    }

    /// End to end over stub SDK roots: the grant-less axis answers
    /// incompatible with the `experiment_not_enabled_off_by_default` failure
    /// at the `in` modifier, the grant-carrying axis clean, and the broken
    /// root is one isolated `sdk_unavailable` row — all under one
    /// successful exit.
    #[test]
    fn compat_end_to_end_differentiated_matrix() {
        let root = fixture("e2e");
        let args = CompatArgs {
            path: root.join("lib/a.dart"),
            dir: root.clone(),
            contexts: vec![],
            sdk_roots: vec![
                root.join("sdks/old"),
                root.join("sdks/new"),
                root.join("sdks/broken"),
            ],
            verbosity: Verbosity::Compact,
            format: crate::OutputFormat::Json,
        };
        let mut out: Vec<u8> = Vec::new();
        let code = run(&args, &mut out);
        assert_eq!(code, exit::CLEAN, "incompatible axes are data, not failure");

        let json: serde_json::Value =
            serde_json::from_str(&String::from_utf8(out).expect("UTF-8")).expect("one object");
        assert_eq!(json["schema_version"], 1);
        assert_eq!(
            json["root"],
            root.canonicalize().expect("root").display().to_string(),
            "the envelope carries the analysis root once"
        );
        assert_eq!(json["file"], "lib/a.dart", "the subject spells located");
        let matrix = json["matrix"].as_array().expect("matrix");
        assert_eq!(matrix.len(), 3, "one row per --sdk-root, in CLI order");

        assert_eq!(matrix[0]["sdk"], "3.5.0");
        assert_eq!(matrix[0]["compatible"], false);
        assert_eq!(
            matrix[0]["first_failure"]["code"],
            "experiment_not_enabled_off_by_default"
        );
        assert_eq!(
            matrix[0]["first_failure"]["file"], "lib/a.dart",
            "the failure file is the located spelling, not the raw path"
        );
        assert_eq!(matrix[0]["first_failure"]["line"], 1);
        assert_eq!(
            matrix[0]["first_failure"]["col"], 11,
            "the `in` modifier span"
        );
        assert!(matrix[0].get("error").is_none());

        assert_eq!(matrix[1]["sdk"], "3.13.1");
        assert_eq!(matrix[1]["compatible"], true);
        assert!(matrix[1].get("first_failure").is_none());
        assert!(matrix[1].get("error").is_none());

        assert_eq!(
            matrix[2]["sdk"],
            root.join("sdks/broken").display().to_string()
        );
        assert_eq!(matrix[2]["compatible"], false);
        assert_eq!(matrix[2]["error"]["kind"], "sdk_unavailable");
        assert!(
            matrix[2]["error"]["message"]
                .as_str()
                .expect("message")
                .contains("sdks/broken"),
            "the load error names the offending root"
        );
        assert!(matrix[2].get("first_failure").is_none());

        fs::remove_dir_all(&root).ok();
    }

    /// The minimal tier's row shape, end to end: every axis keeps the
    /// verdict + identity pair (`sdk`/`compatible`) and drops the evidence
    /// keys — the analyzed axis's `first_failure` and the isolated axis's
    /// `error` (one compact run away). The other sections ride unchanged.
    #[test]
    fn minimal_tier_keeps_the_verdict_rows_only() {
        let root = fixture("minimal");
        let args = CompatArgs {
            path: root.join("lib/a.dart"),
            dir: root.clone(),
            contexts: vec![],
            sdk_roots: vec![
                root.join("sdks/old"),
                root.join("sdks/new"),
                root.join("sdks/broken"),
            ],
            verbosity: Verbosity::Minimal,
            format: crate::OutputFormat::Json,
        };
        let mut out: Vec<u8> = Vec::new();
        assert_eq!(run(&args, &mut out), exit::CLEAN);
        let json: serde_json::Value =
            serde_json::from_str(&String::from_utf8(out).expect("UTF-8")).expect("one object");
        assert_eq!(json["schema_version"], 1);
        assert_eq!(
            json["root"],
            root.canonicalize().expect("root").display().to_string(),
            "the locator root rides at every tier (the subject always does)"
        );
        assert_eq!(json["file"], "lib/a.dart", "the subject label stays");
        let matrix = json["matrix"].as_array().expect("matrix");
        assert_eq!(matrix.len(), 3, "one row per axis, in CLI order");
        for (axis, sdk) in matrix.iter().zip(["3.5.0", "3.13.1"]) {
            assert_eq!(axis["sdk"], sdk, "the axis identity stays");
            assert!(
                axis.get("first_failure").is_none() && axis.get("error").is_none(),
                "evidence drops at minimal: {axis}"
            );
        }
        assert_eq!(matrix[0]["compatible"], false, "the verdict stays");
        assert_eq!(matrix[1]["compatible"], true, "the verdict stays");
        assert_eq!(matrix[2]["compatible"], false, "the verdict stays");

        fs::remove_dir_all(&root).ok();
    }

    /// Usage tier: a target outside the analyzed workspace.
    #[test]
    fn target_outside_workspace_is_usage() {
        let root = fixture("usage");
        let args = CompatArgs {
            path: root.join("lib/missing.dart"),
            dir: root.clone(),
            contexts: vec![],
            sdk_roots: vec![root.join("sdks/new")],
            verbosity: Verbosity::Compact,
            format: crate::OutputFormat::Json,
        };
        assert_eq!(run(&args, &mut Vec::new()), exit::USAGE);
        fs::remove_dir_all(&root).ok();
    }

    /// The matrix preserves the caller's axis order even when a path is
    /// relative (resolved against the process cwd by the OS, matching the
    /// other faces' argument handling).
    #[test]
    fn relative_sdk_roots_keep_axis_order() {
        let root = fixture("relative");
        let args = CompatArgs {
            path: root.join("lib/a.dart"),
            dir: root.clone(),
            contexts: vec![],
            sdk_roots: vec![root.join("sdks/new"), root.join("sdks/old")],
            verbosity: Verbosity::Compact,
            format: crate::OutputFormat::Json,
        };
        let mut out: Vec<u8> = Vec::new();
        assert_eq!(run(&args, &mut out), exit::CLEAN);
        let json: serde_json::Value =
            serde_json::from_str(&String::from_utf8(out).expect("UTF-8")).expect("one object");
        let matrix = json["matrix"].as_array().expect("matrix");
        assert_eq!(matrix[0]["sdk"], "3.13.1", "first axis answers first");
        assert_eq!(matrix[1]["sdk"], "3.5.0", "second axis answers second");
        fs::remove_dir_all(&root).ok();
    }

    /// Writes the two-context config at the workspace root; `new` is
    /// declared first on purpose — file order, not the sorted order.
    fn write_context_config(root: &std::path::Path) {
        fs::write(
            root.join("dartq.yaml"),
            "version: 1\ncontexts:\n  new:\n    sdk: path:sdks/new\n  old:\n    sdk: path:sdks/old\n",
        )
        .expect("config");
    }

    /// The dartq.yaml contract end to end: a config declaring two contexts
    /// is the whole axis set — no `--sdk-root`, no `--context` — and the
    /// matrix answers in file order with the frozen row shape.
    #[test]
    fn config_contexts_drive_the_matrix_without_sdk_root() {
        let root = fixture("cfgmatrix");
        write_context_config(&root);
        let args = CompatArgs {
            path: root.join("lib/a.dart"),
            dir: root.clone(),
            contexts: vec![],
            sdk_roots: vec![],
            verbosity: Verbosity::Compact,
            format: crate::OutputFormat::Json,
        };
        let mut out: Vec<u8> = Vec::new();
        assert_eq!(run(&args, &mut out), exit::CLEAN);
        let json: serde_json::Value =
            serde_json::from_str(&String::from_utf8(out).expect("UTF-8")).expect("one object");
        let matrix = json["matrix"].as_array().expect("matrix");
        assert_eq!(matrix.len(), 2, "one row per declared context");
        assert_eq!(
            matrix[0]["sdk"], "3.13.1",
            "file order: `new` declared first"
        );
        assert_eq!(matrix[0]["compatible"], true);
        assert_eq!(matrix[1]["sdk"], "3.5.0");
        assert_eq!(matrix[1]["compatible"], false);
        assert_eq!(
            matrix[1]["first_failure"]["code"],
            "experiment_not_enabled_off_by_default"
        );
        fs::remove_dir_all(&root).ok();
    }

    /// `--context` selects a subset (explicit `--sdk-root` roots keep their
    /// CLI-order lead) and duplicate roots collapse into one row.
    #[test]
    fn context_flag_selects_subset_and_dedups() {
        let root = fixture("cfgselect");
        write_context_config(&root);

        let mut out: Vec<u8> = Vec::new();
        let args = CompatArgs {
            path: root.join("lib/a.dart"),
            dir: root.clone(),
            contexts: vec!["old".to_owned()],
            sdk_roots: vec![root.join("sdks/new")],
            verbosity: Verbosity::Compact,
            format: crate::OutputFormat::Json,
        };
        assert_eq!(run(&args, &mut out), exit::CLEAN);
        let json: serde_json::Value =
            serde_json::from_str(&String::from_utf8(out).expect("UTF-8")).expect("one object");
        let matrix = json["matrix"].as_array().expect("matrix");
        assert_eq!(matrix.len(), 2);
        assert_eq!(matrix[0]["sdk"], "3.13.1", "the explicit flag axis leads");
        assert_eq!(matrix[1]["sdk"], "3.5.0", "the selected context follows");

        let mut out: Vec<u8> = Vec::new();
        let args = CompatArgs {
            contexts: vec!["old".to_owned(), "old".to_owned()],
            sdk_roots: vec![],
            ..args
        };
        assert_eq!(run(&args, &mut out), exit::CLEAN);
        let json: serde_json::Value =
            serde_json::from_str(&String::from_utf8(out).expect("UTF-8")).expect("one object");
        let matrix = json["matrix"].as_array().expect("matrix");
        assert_eq!(matrix.len(), 1, "repeated labels resolve to one axis");
        assert_eq!(matrix[0]["sdk"], "3.5.0");
        fs::remove_dir_all(&root).ok();
    }

    /// Usage tier: an unknown label, and `--context` where no dartq.yaml
    /// declares contexts.
    #[test]
    fn context_errors_are_usage() {
        let root = fixture("cfgerrors");
        write_context_config(&root);
        let unknown = CompatArgs {
            path: root.join("lib/a.dart"),
            dir: root.clone(),
            contexts: vec!["nope".to_owned()],
            sdk_roots: vec![],
            verbosity: Verbosity::Compact,
            format: crate::OutputFormat::Json,
        };
        assert_eq!(run(&unknown, &mut Vec::new()), exit::USAGE);

        let bare = fixture("cfgbare");
        let no_config = CompatArgs {
            dir: bare.clone(),
            contexts: vec!["old".to_owned()],
            ..unknown
        };
        assert_eq!(run(&no_config, &mut Vec::new()), exit::USAGE);
        fs::remove_dir_all(&root).ok();
        fs::remove_dir_all(&bare).ok();
    }
}
