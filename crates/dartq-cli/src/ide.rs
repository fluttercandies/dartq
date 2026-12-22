//! `dartq ide`: reuse the IDE's analysis server for `dartq analyze`
//! (`dartq_analyzer_host::ide`). `enable` points the installed VS Code
//! and JetBrains IDEs at dartq's proxy once, `disable` puts them back,
//! `status` reports the wiring and the live IDE sessions, `proxy` is what
//! the IDEs' trampoline runs.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use clap::{Args, Subcommand};
use dartq_analyzer_host::ide::enable::{self, Machine, Os, Report};

use crate::exit;

#[derive(Args)]
pub(crate) struct IdeArgs {
    #[command(subcommand)]
    cmd: IdeFace,
}

#[derive(Subcommand)]
enum IdeFace {
    /// Point the installed IDEs at dartq once: `dart.analyzerPath` in the
    /// user settings of VS Code, Insiders, Cursor, Windsurf, VSCodium and
    /// Kiro (where the Dart extension is installed), and one
    /// `-Ddart.server.vm.options` line in each JetBrains product's
    /// vmoptions file. Turns `ide.enabled` on in ~/.dartq/dartq.yaml.
    /// Every edit is backed up and undone by `disable`; run it again after
    /// installing another IDE. VS Code picks the change up by itself,
    /// JetBrains IDEs need one restart.
    ///
    /// `--project` wires a repository instead, for everyone who clones it:
    /// the trampoline goes into the repository and its
    /// `.vscode/settings.json` points at it (a workspace setting wins over
    /// the user's). Commit both; a clone without dartq gets the stock
    /// server.
    Enable {
        /// Wire the repository at DIR (default: the enclosing git
        /// repository, else the current directory) instead of the user's
        /// IDEs.
        #[arg(long, value_name = "DIR")]
        project: Option<Option<PathBuf>>,
        /// Where the repository's trampoline goes, relative to it.
        #[arg(long, value_name = "PATH", requires = "project",
              default_value = enable::PROJECT_TRAMPOLINE)]
        path: PathBuf,
        /// Also replace a `dart.analyzerPath` the user set, and edit a
        /// settings or vmoptions file reached through a symlink (`disable`
        /// restores both).
        #[arg(long)]
        force: bool,
        /// Print what would change; write nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Undo `enable`: restore every IDE file it edited, turn `ide.enabled`
    /// off. A JetBrains IDE stops using dartq at its next restart.
    Disable {
        /// Undo `enable --project` for the repository at DIR (default as
        /// for `enable`): restore its `.vscode/settings.json`.
        #[arg(long, value_name = "DIR")]
        project: Option<Option<PathBuf>>,
        /// Also delete ~/.dartq/ide (the trampoline and the backups) —
        /// kept while a JetBrains IDE that was just reverted may still
        /// start it or a project still needs its backups; with
        /// `--project`, the repository's trampoline.
        #[arg(long)]
        purge: bool,
    },
    /// JSON lines: the wiring (switch, trampoline, dartq), one line per IDE
    /// found (`configured`, `not configured` or `skipped` with the reason,
    /// and `next` when there is something to do), then one line per live
    /// IDE session: whether it can answer `dartq analyze`, why not, and
    /// `next`: what to do about it.
    Status,
    /// Run the language server between the IDE and `--dart`'s SDK — the
    /// trampoline's command, not a user face.
    #[command(hide = true)]
    Proxy {
        /// Exit 0 at once, reading nothing, when this dartq runs the proxy
        /// under `--contract`: the trampoline's probe.
        #[arg(long)]
        check: bool,
        /// The trampoline's contract version; an unknown one fails
        /// `--check`, so the trampoline runs the stock server.
        #[arg(long, default_value_t = CONTRACT)]
        contract: u32,
        #[arg(long, required_unless_present = "check")]
        dart: Option<PathBuf>,
        /// The language server's arguments, as the IDE passed them.
        #[arg(last = true)]
        args: Vec<String>,
    },
}

/// The trampoline contract this dartq serves: `ide proxy --dart <vm> --
/// <the IDE's arguments>` on the trampoline's own stdio.
const CONTRACT: u32 = 1;

/// Runs the trampoline's probe once: the first start of a freshly
/// installed binary can take seconds (macOS scans it), past the 3 s the
/// trampoline gives its probe — the IDE would then start the stock
/// server without a word. The outcome is the trampoline's to judge.
fn warm(dartq: &Path) {
    let _ = std::process::Command::new(dartq)
        .args([
            "ide",
            "proxy",
            "--check",
            "--contract",
            &CONTRACT.to_string(),
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

pub(crate) fn run(args: &IdeArgs) -> u8 {
    match &args.cmd {
        IdeFace::Enable {
            project: Some(dir),
            path,
            force,
            dry_run,
        } => with_home("enable", |home, _| {
            let root = project_root(dir.as_deref()).map_err(|error| refuse("enable", &error))?;
            let validate = |text: &str| {
                dartq_commands::config::validate(text).map_err(|error| error.to_string())
            };
            enable::enable_project(home, &root, path, *force, *dry_run, &validate)
                .map_err(|error| refuse("enable", &error))
        }),
        IdeFace::Enable {
            project: None,
            force,
            dry_run,
            ..
        } => with_home("enable", |home, os| {
            let dartq = dartq_entry().map_err(|error| refuse("enable", &error))?;
            let validate = |text: &str| {
                dartq_commands::config::validate(text).map_err(|error| error.to_string())
            };
            let report = enable::enable(
                &Machine::current(home, os),
                &dartq,
                *force,
                *dry_run,
                &validate,
            )
            .map_err(|error| refuse("enable", &error))?;
            if !*dry_run {
                warm(&dartq);
            }
            Ok(report)
        }),
        IdeFace::Disable {
            project: Some(dir),
            purge,
        } => with_home("disable", |home, _| {
            let root = project_root(dir.as_deref()).map_err(|error| refuse("disable", &error))?;
            Ok(enable::disable_project(home, &root, *purge))
        }),
        IdeFace::Disable {
            project: None,
            purge,
        } => with_home("disable", |home, os| {
            Ok(enable::disable(&Machine::current(home, os), *purge))
        }),
        IdeFace::Status => {
            let Some(home) = std::env::home_dir() else {
                eprintln!("dartq ide status: cannot locate the home directory");
                return exit::USAGE;
            };
            let project = std::env::current_dir()
                .ok()
                .and_then(|cwd| dartq_commands::config::project_config_file(&cwd))
                .and_then(|file| std::fs::read_to_string(file).ok());
            let machine = Os::current().map(|os| Machine::current(&home, os));
            let workspace = std::env::current_dir().ok().and_then(|cwd| {
                cwd.ancestors()
                    .find(|dir| dir.join(".vscode").join("settings.json").is_file())
                    .map(Path::to_path_buf)
            });
            let lines = enable::status(
                machine.as_ref(),
                &home,
                workspace.as_deref(),
                project.as_deref(),
            );
            for line in lines {
                println!("{line}");
            }
            for line in dartq_analyzer_host::ide::status() {
                println!("{line}");
            }
            exit::CLEAN
        }
        IdeFace::Proxy { contract, .. } if *contract != CONTRACT => {
            eprintln!(
                "dartq ide proxy: trampoline contract {contract} is not {CONTRACT}; \
                 run `dartq ide enable` (or `--project`) again"
            );
            exit::USAGE
        }
        IdeFace::Proxy { check: true, .. } => exit::CLEAN,
        IdeFace::Proxy { dart, args, .. } => dartq_analyzer_host::ide::proxy(
            dart.as_deref()
                .expect("clap requires --dart without --check"),
            args,
        ),
    }
}

/// `--project`'s repository: DIR, else the enclosing git repository,
/// else the current directory.
fn project_root(dir: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(dir) = dir {
        return Ok(dir.to_path_buf());
    }
    let cwd = std::env::current_dir()
        .map_err(|error| format!("cannot read the current directory: {error}"))?;
    Ok(cwd
        .ancestors()
        .find(|dir| dir.join(".git").exists())
        .unwrap_or(&cwd)
        .to_path_buf())
}

fn refuse(face: &str, error: &str) -> u8 {
    eprintln!("dartq ide {face}: {error}");
    exit::USAGE
}

/// Runs `face` against the user's home directory and prints its report:
/// a refusal is the usage tier, a failed step the internal one.
fn with_home(face: &str, run: impl FnOnce(&Path, Os) -> Result<Report, u8>) -> u8 {
    let Some(home) = std::env::home_dir() else {
        return refuse(face, "cannot locate the home directory");
    };
    let Some(os) = Os::current() else {
        return refuse(face, "only macOS and Linux are supported");
    };
    match run(&home, os) {
        Ok(report) => {
            for line in &report.lines {
                println!("{line}");
            }
            if report.failed {
                exit::INTERNAL_ERROR
            } else {
                exit::CLEAN
            }
        }
        Err(code) => code,
    }
}

/// The dartq the trampoline will run: the `PATH` entry that is this very
/// binary (a Homebrew link survives `brew upgrade`; a versioned install
/// path would not), else this binary's real path.
fn dartq_entry() -> Result<PathBuf, String> {
    let exe = std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .map_err(|error| format!("cannot locate dartq: {error}"))?;
    Ok(path_entry(
        &exe,
        &std::env::var_os("PATH").unwrap_or_default(),
    ))
}

fn path_entry(exe: &Path, path: &OsStr) -> PathBuf {
    std::env::split_paths(path)
        .map(|dir| dir.join("dartq"))
        .find(|entry| {
            entry.is_absolute() && std::fs::canonicalize(entry).is_ok_and(|real| real == exe)
        })
        .unwrap_or_else(|| exe.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The trampoline runs the `PATH` spelling of this binary, not its
    /// versioned real path, and this binary's path when `PATH` has none.
    #[test]
    fn the_path_entry_that_is_this_binary_wins() {
        let tmp = tempfile::tempdir().expect("tmp");
        let real = std::fs::canonicalize(tmp.path()).expect("real");
        let cellar = real.join("cellar").join("1.0");
        let bin = real.join("bin");
        let other = real.join("other");
        for dir in [&cellar, &bin, &other] {
            std::fs::create_dir_all(dir).expect("dir");
        }
        let exe = cellar.join("dartq");
        std::fs::write(&exe, "").expect("exe");
        std::fs::write(other.join("dartq"), "").expect("other dartq");
        std::os::unix::fs::symlink(&exe, bin.join("dartq")).expect("link");
        let path = std::env::join_paths([&other, &bin]).expect("path");
        assert_eq!(path_entry(&exe, &path), bin.join("dartq"));
        let path = std::env::join_paths([&other]).expect("path");
        assert_eq!(path_entry(&exe, &path), exe);
    }
}
