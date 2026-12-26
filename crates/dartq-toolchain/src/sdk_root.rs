//! The Dart SDK root behind a `dart` executable, whatever installed it.
//!
//! The executable's real path (symbolic links resolved) sits in one of two
//! layouts: a plain SDK's `<sdk>/bin/dart` — the archive, setup-dart's
//! tool cache (`…/dart/<version>/x64`), Homebrew's `libexec`, apt's
//! `/usr/lib/dart`, both reached through links from a `bin` folder on
//! `PATH` — or Flutter's wrapper script `<flutter>/bin/dart`, whose SDK
//! sits at `<flutter>/bin/cache/dart-sdk` (a Flutter checkout, fvm, the
//! Flutter snap's checkout). A version manager's shim (mise's link to its
//! own binary, asdf's script in a `shims` folder) is in neither: which SDK
//! it runs depends on the directory it runs in, so the manager is asked —
//! `mise which dart`, `asdf which dart` — the question that names the
//! executable without running it, installing anything, or writing a file.
//! Any other manager's shim in a `shims` folder (proto's, scoop's, a
//! pyenv-style script) is run once with a one-line script that prints
//! the VM's own executable: written in a folder of dartq's cache only the
//! user may open, run with an empty package config so no `pubspec.yaml`,
//! package or build hook of the directory is read, and removed.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// How long the shim's manager may take to answer: mise and asdf name
/// the executable in about 10 ms and a VM runs the probe script in about
/// half a second, but a first resolution or a loaded host takes longer,
/// and another manager's shim may first install the version it pins.
/// The shim itself would take as long to run `dart analyze`, so a long
/// wait costs nothing the user's own command would not; an answer
/// missing past it leaves the SDK unknown, never guessed.
const TIMEOUT: Duration = Duration::from_secs(20);
/// How long a manager's silence is kept on disk: past it the manager is
/// asked again, as it is once the stamp moves.
const UNANSWERED_FOR: Duration = Duration::from_mins(10);
/// How long a wait goes before it says what it waits for.
const NOTE_AFTER: Duration = Duration::from_secs(2);

/// How the executable behind a shim is learned.
#[derive(Debug, PartialEq, Eq)]
enum Shim {
    /// The version manager's `which` (mise, asdf).
    Which(PathBuf),
    /// Run through the shim, the VM names itself (any other manager).
    Run,
}

/// The SDK root behind `dart`: the first layout root `qualifies` accepts
/// — the real binary's, else, for a version manager's shim, the one
/// behind the executable the manager names. `None` when nothing
/// qualifies.
#[must_use]
pub fn sdk_root_behind(dart: &Path, qualifies: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    sdk_root_behind_within(dart, qualifies, TIMEOUT)
}

/// [`sdk_root_behind`] with the manager given `timeout` to answer — a
/// caller that runs through the shim whatever the answer (`dart analyze`
/// per run) need not wait as long as one that cannot do without it.
#[must_use]
pub fn sdk_root_behind_within(
    dart: &Path,
    qualifies: impl Fn(&Path) -> bool,
    timeout: Duration,
) -> Option<PathBuf> {
    behind(dart, qualifies, cache_dir().as_deref(), timeout)
}

fn behind(
    dart: &Path,
    qualifies: impl Fn(&Path) -> bool,
    cache: Option<&Path>,
    timeout: Duration,
) -> Option<PathBuf> {
    let real = std::fs::canonicalize(dart).unwrap_or_else(|_| dart.to_path_buf());
    layout_root(&real, &qualifies).or_else(|| {
        let cwd = std::env::current_dir().ok()?;
        let shim = shim(dart, &real)?;
        let resolved = which(&shim, dart, &cwd, cache, timeout)?;
        let resolved = std::fs::canonicalize(&resolved).unwrap_or(resolved);
        (resolved != real)
            .then(|| layout_root(&resolved, &qualifies))
            .flatten()
    })
}

/// The root `dart` sits in: Flutter's embedded SDK first (a Flutter
/// root's `bin/..` is no SDK), then the plain SDK.
fn layout_root(dart: &Path, qualifies: &impl Fn(&Path) -> bool) -> Option<PathBuf> {
    let bin = dart.parent()?;
    [
        bin.join("cache").join("dart-sdk"),
        bin.parent()?.to_path_buf(),
    ]
    .into_iter()
    .find(|root| qualifies(root))
}

/// Whose shim `dart` is: mise's shim is a link to mise itself (`rtx`
/// its former name); asdf's is a script in a `shims` folder that execs
/// asdf (`exec <asdf> exec "dart" "$@"`); any other executable in a
/// `shims` folder is another manager's. `None` for anything else.
fn shim(dart: &Path, real: &Path) -> Option<Shim> {
    let name = real.file_stem().and_then(|name| name.to_str());
    if matches!(name, Some("mise" | "rtx")) {
        return Some(Shim::Which(real.to_path_buf()));
    }
    if dart.parent()?.file_name()? != "shims" {
        return None;
    }
    let asdf = std::fs::read_to_string(real).ok().and_then(|script| {
        script.lines().find_map(|line| {
            let mut words = line.split_whitespace();
            (words.next() == Some("exec")).then_some(())?;
            let program = words.next()?;
            (words.next() == Some("exec") && Path::new(program).file_name()? == "asdf")
                .then(|| PathBuf::from(program))
        })
    });
    Some(asdf.map_or(Shim::Run, Shim::Which))
}

/// The executable behind the shim `dart` in `cwd`. The answer is kept in
/// `cache` under a digest of what can change it (see [`stamp`]), so an
/// unchanged directory asks once; so is a manager's silence past
/// `timeout`, for [`UNANSWERED_FOR`], which a wait as long or shorter
/// does not ask again.
fn which(
    shim: &Shim,
    dart: &Path,
    cwd: &Path,
    cache: Option<&Path>,
    timeout: Duration,
) -> Option<PathBuf> {
    // A stamp that cannot pin the answer keeps nothing: the manager is
    // asked every time. A folder another user owns, or could replace, is
    // never read.
    let cache = cache.and_then(private_dir);
    let cache = cache.as_deref();
    let kept = cache.and_then(|dir| {
        sweep_old_entries(dir);
        let stamp = stamp(shim, dart, cwd)?;
        let entry = Entry::new(&shim_manager(shim, dart), dart, cwd, &stamp)?;
        Some((dir.join(entry_name(dart, cwd)), entry))
    });
    match kept
        .as_ref()
        .and_then(|(file, entry)| cached(file, entry, timeout))
    {
        Some(Kept::Answer(path)) => return Some(path),
        Some(Kept::Unanswered(why)) => {
            unanswered(dart, cwd, why);
            return None;
        }
        None => {}
    }
    if unanswered_why(dart, cwd).is_some() {
        return None;
    }
    let path = match shim {
        Shim::Which(manager) => ask(manager, dart, cwd, timeout),
        Shim::Run => cache.and_then(|cache| probe(dart, cwd, cache, timeout)),
    };
    if let Some((file, entry)) = &kept {
        match (&path, unanswered_why(dart, cwd)) {
            (Some(path), _) => remember(file, entry, path),
            (None, Some(why)) => remember_unanswered(file, entry, timeout, &why),
            (None, None) => {}
        }
    }
    path
}

/// The program that answers for `shim`: the manager, or the shim's real
/// executable.
fn shim_manager(shim: &Shim, dart: &Path) -> PathBuf {
    match shim {
        Shim::Which(manager) => manager.clone(),
        Shim::Run => std::fs::canonicalize(dart).unwrap_or_else(|_| dart.to_path_buf()),
    }
}

/// `manager which <tool>` run in `cwd`: the absolute path it prints when
/// it exits 0 within `timeout`.
fn ask(manager: &Path, dart: &Path, cwd: &Path, timeout: Duration) -> Option<PathBuf> {
    let tool = dart.file_stem()?;
    let mut command = Command::new(manager);
    command
        .arg("which")
        .arg(tool)
        .current_dir(cwd)
        // Belt and braces: `which` installs nothing, whatever mise's
        // settings say.
        .env("MISE_AUTO_INSTALL", "0")
        .env("MISE_NOT_FOUND_AUTO_INSTALL", "0");
    let what = format!("`{} which {}`", manager.display(), tool.to_string_lossy());
    answer(command, dart, cwd, timeout, &what)
}

/// What the VM behind the shim `dart` reports running, in `cwd`: a script
/// that prints `Platform.resolvedExecutable`, run with an empty package
/// config, both files new in a folder of `cache` only this user may
/// open, and removed after.
fn probe(dart: &Path, cwd: &Path, cache: &Path, timeout: Duration) -> Option<PathBuf> {
    let dir = private_dir(&cache.join("probe"))?;
    // A random name: one a crashed run left behind under a reused pid
    // never blocks this run's exclusive create.
    let stem = dir.join(format!("{:016x}", random()));
    let script = stem.with_extension("dart");
    let packages = stem.with_extension("json");
    let written = create_private(
        &script,
        "import 'dart:io';\nvoid main() => stdout.write(Platform.resolvedExecutable);\n",
    )
    .and_then(|()| create_private(&packages, r#"{"configVersion":2,"packages":[]}"#));
    let path = written.ok().and_then(|()| {
        let mut command = Command::new(dart);
        let mut flag = std::ffi::OsString::from("--packages=");
        flag.push(&packages);
        command.arg(flag).arg(&script).current_dir(cwd);
        let what = format!(
            "{} (running a script that prints its executable)",
            dart.display()
        );
        answer(command, dart, cwd, timeout, &what)
    });
    let _ = std::fs::remove_file(&script);
    let _ = std::fs::remove_file(&packages);
    path
}

/// The absolute path `command` prints when it exits 0 within `timeout` —
/// the read and the exit both count. A wait past [`NOTE_AFTER`] says on
/// stderr what it waits for. Past `timeout` the program is killed and the
/// lookup of `dart` in `cwd` is recorded as unanswered (`what` names the
/// program).
fn answer(
    mut command: Command,
    dart: &Path,
    cwd: &Path,
    timeout: Duration,
    what: &str,
) -> Option<PathBuf> {
    let deadline = Instant::now() + timeout;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut out = Vec::new();
        let read = std::io::Read::read_to_end(&mut stdout, &mut out);
        let _ = send.send(read.map(|_| out));
    });
    let mut answer = receive.recv_timeout(NOTE_AFTER.min(timeout));
    if matches!(answer, Err(std::sync::mpsc::RecvTimeoutError::Timeout)) && timeout > NOTE_AFTER {
        eprintln!(
            "dartq: waiting for {what} to name the SDK behind {} (up to {} s)",
            dart.display(),
            timeout.as_secs()
        );
        answer = receive.recv_timeout(deadline.saturating_duration_since(Instant::now()));
    }
    // A program that closed its stdout but stays up is waited for until
    // the same deadline.
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) if matches!(answer, Ok(Ok(_))) => break Some(status),
            Ok(None) if matches!(answer, Ok(Ok(_))) && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(2));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let Some(status) = status else {
        if !matches!(answer, Ok(Err(_))) {
            unanswered(
                dart,
                cwd,
                format!("{what} gave no answer within {} s", timeout.as_secs_f32()),
            );
        }
        return None;
    };
    let Ok(Ok(out)) = answer else {
        return None;
    };
    if !status.success() {
        return None;
    }
    let path = PathBuf::from(String::from_utf8(out).ok()?.trim());
    path.is_absolute().then_some(path)
}

/// The managers that gave no answer in this process, by shim and folder:
/// a later lookup of the same shim does not wait again.
static UNANSWERED: std::sync::Mutex<Vec<(PathBuf, PathBuf, String)>> =
    std::sync::Mutex::new(Vec::new());

fn unanswered(dart: &Path, cwd: &Path, why: String) {
    if let Ok(mut unanswered) = UNANSWERED.lock() {
        unanswered.push((dart.to_path_buf(), cwd.to_path_buf(), why));
    }
}

fn unanswered_why(dart: &Path, cwd: &Path) -> Option<String> {
    UNANSWERED
        .lock()
        .ok()?
        .iter()
        .find_map(|(shim, dir, why)| (shim == dart && dir == cwd).then(|| why.clone()))
}

/// Why the SDK behind the shim `dart` stayed unknown in this process'
/// working folder: its version manager gave no answer in time. The
/// caller says which SDK it settled on instead, and how to name one.
#[must_use]
pub fn shim_unanswered(dart: &Path) -> Option<String> {
    unanswered_why(dart, &std::env::current_dir().ok()?)
}

/// What the answer for `shim` depends on ([`manager_stamp`],
/// [`run_stamp`]).
fn stamp(shim: &Shim, dart: &Path, cwd: &Path) -> Option<String> {
    match shim {
        Shim::Which(manager) => manager_stamp(manager, dart, cwd),
        Shim::Run => Some(run_stamp(dart, cwd)),
    }
}

/// What another manager's shim may decide by, its rules unknown: the
/// shim and the executable it is; the directory; the manager's
/// environment — the variables named after its home folder (`PROTO_*`
/// for `~/.proto/shims/dart`) — with `HOME`, `PATH` and the XDG folders;
/// that home folder three levels down (its configs and installed
/// versions); in the directory, every folder above it and the home
/// folder, the files named after the manager (`.prototools`) and the
/// version files a manager may read for a tool with a `dart`, as for
/// mise and asdf.
fn run_stamp(dart: &Path, cwd: &Path) -> String {
    use std::fmt::Write as _;
    let real = std::fs::canonicalize(dart).unwrap_or_else(|_| dart.to_path_buf());
    let mut stamp = Stamp::default();
    let _ = write!(
        stamp.text,
        "run\n{}\n{}\n{}\n",
        real.display(),
        dart.display(),
        cwd.display()
    );
    let home_dir = dart.parent().and_then(Path::parent);
    let name = home_dir
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .map(|name| name.trim_start_matches('.').to_lowercase())
        .filter(|name| name.len() > 1);
    let prefix = name
        .as_deref()
        .map(|name| format!("{}_", name.to_uppercase().replace('-', "_")));
    stamp.vars(prefix.as_slice());
    stamp.file(dart);
    stamp.file(&real);
    if let Some(dir) = home_dir {
        stamp.tree(dir, 3);
    }
    let home = std::env::home_dir();
    let outside = home.as_deref().filter(|home| !cwd.starts_with(home));
    for dir in cwd.ancestors().chain(outside) {
        stamp.versions(dir, &[], name.as_deref());
    }
    stamp.text
}

/// What a manager's answer depends on, spelled out, as mise's and asdf's
/// documentation lists it: the manager binary and the shim; the
/// directory; the managers' environment (`MISE_*`, `RTX_*`, `ASDF_*`, a
/// tool's version among them) with `PATH` (a `system` version) and the
/// XDG folders; in the directory, every folder above it and the home
/// folder, the mise and asdf files (`mise.toml`, `.mise.toml`,
/// `mise.local.toml`, `mise.<env>.toml`, `.mise/`, `mise/`, `.miserc.toml`,
/// `.config/mise.toml`, `.config/mise/`, `.config/miserc.toml`, `.rtx.toml`,
/// `.tool-versions` or the name asdf's environment gives it) and the
/// idiomatic version files a manager may read for a tool with a `dart`
/// (`*-version`, `*version`, `.fvmrc`, `.fvm/`, and what an installed
/// plugin declares); the global and system configs, mise's state (which
/// configs are trusted), and the plugins and versions installed. Files are
/// stamped by size, mtime and inode; a file created or removed changes
/// the listing.
///
/// `None` where no stamp can pin the answer: a mise config with a
/// template (which may run a command or read any file), one that renames
/// the config files, and a plugin whose version files cannot be read off
/// its declaration.
fn manager_stamp(manager: &Path, dart: &Path, cwd: &Path) -> Option<String> {
    use std::fmt::Write as _;
    let mut stamp = Stamp::default();
    let _ = write!(
        stamp.text,
        "{}\n{}\n{}\n",
        manager.display(),
        dart.display(),
        cwd.display()
    );
    stamp.vars(&["MISE_".to_owned(), "RTX_".to_owned(), "ASDF_".to_owned()]);
    stamp.file(manager);
    stamp.file(dart);
    let var = |name: &str| {
        std::env::var_os(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    let home = std::env::home_dir();
    let at_home = |relative: &str| home.as_ref().map(|home| home.join(relative));
    let config = var("XDG_CONFIG_HOME").or_else(|| at_home(".config"));
    let data = var("XDG_DATA_HOME").or_else(|| at_home(".local/share"));
    let state = var("XDG_STATE_HOME").or_else(|| at_home(".local/state"));
    let mise_data = var("MISE_DATA_DIR").or_else(|| data.map(|data| data.join("mise")));
    let asdf_data = var("ASDF_DATA_DIR").or_else(|| at_home(".asdf"));
    // The plugins first: the version files they declare are looked for
    // in every folder below.
    let mut names: Vec<String> = [
        "ASDF_TOOL_VERSIONS_FILENAME",
        "ASDF_DEFAULT_TOOL_VERSIONS_FILENAME",
        "MISE_DEFAULT_CONFIG_FILENAME",
        "MISE_DEFAULT_TOOL_VERSIONS_FILENAME",
    ]
    .into_iter()
    .filter_map(|name| std::env::var(name).ok())
    .collect();
    for plugins in [&mise_data, &asdf_data]
        .into_iter()
        .flatten()
        .map(|data| data.join("plugins"))
    {
        stamp.tree(&plugins, 3);
        names.extend(declared_files(&plugins)?);
    }
    for installs in [&mise_data, &asdf_data].into_iter().flatten() {
        stamp.tree(&installs.join("installs"), 1);
    }
    let outside = home.as_deref().filter(|home| !cwd.starts_with(home));
    for dir in cwd.ancestors().chain(outside) {
        stamp.versions(dir, &names, None);
    }
    for file in [
        var("MISE_GLOBAL_CONFIG_FILE"),
        var("MISE_SYSTEM_CONFIG_FILE"),
        var("ASDF_CONFIG_FILE").or_else(|| at_home(".asdfrc")),
    ]
    .into_iter()
    .flatten()
    {
        stamp.config(&file, 0);
    }
    for dir in [
        var("MISE_CONFIG_DIR").or_else(|| config.map(|config| config.join("mise"))),
        var("MISE_SYSTEM_CONFIG_DIR").or_else(|| Some(PathBuf::from("/etc/mise"))),
    ]
    .into_iter()
    .flatten()
    {
        stamp.config(&dir, 3);
    }
    if let Some(state) = var("MISE_STATE_DIR").or_else(|| state.map(|state| state.join("mise"))) {
        stamp.tree(&state, 2);
    }
    (!stamp.unpinned).then_some(stamp.text)
}

/// A stamp in the making ([`stamp`]).
#[derive(Default)]
struct Stamp {
    text: String,
    /// A config the stamp cannot pin the answer of was met.
    unpinned: bool,
}

impl Stamp {
    /// The environment variables named with one of `prefixes`, with
    /// `HOME`, `PATH` (a `system` version) and the XDG folders.
    fn vars(&mut self, prefixes: &[String]) {
        use std::fmt::Write as _;
        let mut vars: Vec<(std::ffi::OsString, std::ffi::OsString)> = std::env::vars_os()
            .filter(|(name, _)| {
                name.to_str().is_some_and(|name| {
                    prefixes
                        .iter()
                        .any(|prefix| name.starts_with(prefix.as_str()))
                        || [
                            "HOME",
                            "PATH",
                            "XDG_CONFIG_HOME",
                            "XDG_DATA_HOME",
                            "XDG_STATE_HOME",
                        ]
                        .contains(&name)
                })
            })
            .collect();
        vars.sort();
        for (name, value) in &vars {
            let _ = writeln!(self.text, "{}={}", name.display(), value.display());
        }
    }

    /// The version files in `dir` (the names asdf's and mise's
    /// environment and the installed plugins give them among them, and
    /// any holding `mark`): their names, and the stamps of the files and
    /// of their folders' trees.
    fn versions(&mut self, dir: &Path, names: &[String], mark: Option<&str>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut found: Vec<std::ffi::OsString> = entries
            .filter_map(|entry| Some(entry.ok()?.file_name()))
            .filter(|name| {
                name.to_str().is_some_and(|name| {
                    name == ".config"
                        || name.contains("mise")
                        || name.contains("rtx")
                        || name.contains("tool-versions")
                        || name.ends_with("version")
                        || name.starts_with(".fvm")
                        || names.iter().any(|named| named == name)
                        || mark.is_some_and(|mark| name.contains(mark))
                })
            })
            .collect();
        found.sort();
        for name in found {
            let path = dir.join(&name);
            if name == ".config" {
                self.dot_config(&path);
            } else if name.to_str().is_some_and(|name| name.starts_with(".fvm")) {
                // fvm's folder links the SDKs: its own entries only.
                self.tree(&path, 1);
            } else {
                self.config(&path, 3);
            }
        }
    }

    /// A project's `.config` folder: its mise entries only.
    fn dot_config(&mut self, dir: &Path) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut found: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.contains("mise"))
            })
            .map(|entry| entry.path())
            .collect();
        found.sort();
        for path in found {
            self.config(&path, 3);
        }
    }

    /// [`Stamp::tree`] over a config file or folder, whose TOML files are
    /// read too: a mise template (which may run a command or read any
    /// file) and the settings that rename the config files leave the
    /// stamp unpinned.
    fn config(&mut self, path: &Path, depth: u32) {
        const UNPINNED: [&str; 4] = [
            "{{",
            "{%",
            "override_config_filenames",
            "override_tool_versions_filenames",
        ];
        if !self.file(path) {
            if path
                .extension()
                .is_some_and(|extension| extension == "toml")
                && let Ok(text) = std::fs::read_to_string(path)
                && UNPINNED.iter().any(|mark| text.contains(mark))
            {
                self.unpinned = true;
            }
            return;
        }
        if depth == 0 {
            return;
        }
        let Ok(entries) = std::fs::read_dir(path) else {
            return;
        };
        let mut children: Vec<PathBuf> = entries
            .filter_map(|entry| Some(entry.ok()?.path()))
            .collect();
        children.sort();
        for child in children {
            self.config(&child, depth - 1);
        }
    }

    /// `path`'s stamp and, `depth` levels down, its entries'.
    fn tree(&mut self, path: &Path, depth: u32) {
        if !self.file(path) || depth == 0 {
            return;
        }
        let Ok(entries) = std::fs::read_dir(path) else {
            return;
        };
        let mut children: Vec<PathBuf> = entries
            .filter_map(|entry| Some(entry.ok()?.path()))
            .collect();
        children.sort();
        for child in children {
            self.tree(&child, depth - 1);
        }
    }

    /// Appends `path`'s stamp line; whether it is a folder.
    fn file(&mut self, path: &Path) -> bool {
        use std::fmt::Write as _;
        let _ = write!(self.text, "{}", path.display());
        let Ok(metadata) = std::fs::metadata(path) else {
            self.text.push_str(" -\n");
            return false;
        };
        let mtime = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |since| since.as_nanos());
        #[cfg(unix)]
        let inode = std::os::unix::fs::MetadataExt::ino(&metadata);
        #[cfg(not(unix))]
        let inode = 0;
        let _ = writeln!(self.text, " {} {mtime} {inode}", metadata.len());
        metadata.is_dir()
    }
}

/// The version file names the plugins under `plugins` declare: an
/// asdf plugin's `bin/list-legacy-filenames` (one `echo` of the
/// names), a vfox plugin's `legacyFilenames` in `metadata.lua`. `None`
/// when a declaration says them some other way.
fn declared_files(plugins: &Path) -> Option<Vec<String>> {
    let mut names = Vec::new();
    let Ok(entries) = std::fs::read_dir(plugins) else {
        return Some(names);
    };
    for plugin in entries.filter_map(|entry| Some(entry.ok()?.path())) {
        if let Ok(script) = std::fs::read_to_string(plugin.join("bin/list-legacy-filenames")) {
            let mut echoes = script
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty() && !line.starts_with('#'));
            let words = echoes.next()?.strip_prefix("echo ")?;
            if echoes.next().is_some() {
                return None;
            }
            for word in words.split_whitespace() {
                let word = word.trim_matches(|c| c == '"' || c == '\'');
                if word.contains(['$', '`', '*', '?']) {
                    return None;
                }
                names.push(word.split('/').next()?.to_owned());
            }
        }
        if let Ok(metadata) = std::fs::read_to_string(plugin.join("metadata.lua"))
            && let Some(at) = metadata.find("legacyFilenames")
        {
            let list = &metadata[at..];
            let list = &list[list.find('{')? + 1..list.find('}')?];
            for item in list
                .split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty())
            {
                let name = item
                    .strip_prefix('"')
                    .and_then(|item| item.strip_suffix('"'))
                    .or_else(|| item.strip_prefix('\'')?.strip_suffix('\''))?;
                names.push(name.split('/').next()?.to_owned());
            }
        }
    }
    Some(names)
}

/// The version managers' kept answers (`dartq/shims` in the cache
/// folder): `dartq cache stats|gc`'s view of them.
pub struct ManagerCache {
    /// The folder.
    pub root: PathBuf,
}

/// How long a torn answer write must age before `gc` removes it.
const TMP_GRACE: Duration = Duration::from_hours(1);
/// How long a kept answer stands unwritten before `gc` removes it: a
/// stamp that held that long is asked again once at most.
const ENTRY_AGE: Duration = Duration::from_hours(30 * 24);

impl ManagerCache {
    /// The folder under the cache root; `None` with neither
    /// `XDG_CACHE_HOME` nor a home folder.
    #[must_use]
    pub fn discover() -> Option<Self> {
        cache_dir().map(|root| Self { root })
    }

    /// `(entries, bytes)`: the kept answers and every byte under the
    /// folder, torn writes included. Read-only.
    #[must_use]
    pub fn usage(&self) -> (u64, u64) {
        self.files()
            .fold((0, 0), |(entries, bytes), (path, len, _)| {
                (entries + u64::from(!is_tmp(&path)), bytes + len)
            })
    }

    /// Removes what no run reads again: answers whose executable or
    /// folder is gone, answers unwritten for 30 days, unreadable ones
    /// and those of the earlier format, and torn writes older than an
    /// hour. `(entries removed, bytes
    /// freed)`; a file that cannot be removed is skipped.
    #[must_use]
    pub fn gc(&self) -> (u64, u64) {
        let now = std::time::SystemTime::now();
        let age = |mtime: std::time::SystemTime| now.duration_since(mtime).unwrap_or_default();
        let mut removed = (0, 0);
        for (path, len, mtime) in self.files().collect::<Vec<_>>() {
            let dead = if is_tmp(&path) {
                age(mtime) > TMP_GRACE
            } else {
                age(mtime) > ENTRY_AGE || !answer_stands(&path)
            };
            if dead && std::fs::remove_file(&path).is_ok() {
                removed.0 += u64::from(!is_tmp(&path));
                removed.1 += len;
            }
        }
        // A probe a killed run left behind.
        let probes = Self {
            root: self.root.join("probe"),
        };
        for (path, len, mtime) in probes.files().collect::<Vec<_>>() {
            if age(mtime) > TMP_GRACE && std::fs::remove_file(&path).is_ok() {
                removed.1 += len;
            }
        }
        removed
    }

    fn files(&self) -> impl Iterator<Item = (PathBuf, u64, std::time::SystemTime)> {
        std::fs::read_dir(&self.root)
            .into_iter()
            .flatten()
            .filter_map(|entry| {
                let entry = entry.ok()?;
                let metadata = entry.metadata().ok()?;
                (metadata.is_file() && entry.file_name() != SWEPT).then(|| {
                    (
                        entry.path(),
                        metadata.len(),
                        metadata.modified().unwrap_or(std::time::UNIX_EPOCH),
                    )
                })
            })
    }
}

fn is_tmp(path: &Path) -> bool {
    path.extension().is_some_and(|extension| extension == "tmp")
}

/// A kept answer's file: the executable the manager named, then what
/// `gc` reads to tell whether it can still be served — the manager, the
/// shim and the folder it was asked in — then the stamp's digest. The
/// stamp itself (the managers' environment among it, tokens included)
/// never reaches the disk.
#[derive(Debug, PartialEq, Eq)]
struct Entry {
    manager: String,
    dart: String,
    cwd: String,
    digest: String,
}

/// The digest line's prefix: a file without it is a kept answer of the
/// earlier format, which held the stamp in clear.
const DIGEST: &str = "blake3:";

impl Entry {
    /// `None` when a path does not fit on one line.
    fn new(manager: &Path, dart: &Path, cwd: &Path, stamp: &str) -> Option<Self> {
        let line = |path: &Path| {
            let line = path.to_str()?;
            (!line.contains(['\n', '\r'])).then(|| line.to_owned())
        };
        Some(Self {
            manager: line(manager)?,
            dart: line(dart)?,
            cwd: line(cwd)?,
            digest: format!("{DIGEST}{}", blake3::hash(stamp.as_bytes()).to_hex()),
        })
    }

    fn render(&self, path: &str) -> String {
        format!(
            "{path}\n{}\n{}\n{}\n{}\n",
            self.manager, self.dart, self.cwd, self.digest
        )
    }

    /// The executable and the entry `text` holds; `None` for anything but
    /// the current format.
    fn parse(text: &str) -> Option<(PathBuf, Self)> {
        let mut lines = text.strip_suffix('\n')?.split('\n');
        let (Some(path), Some(manager), Some(dart), Some(cwd), Some(digest), None) = (
            lines.next(),
            lines.next(),
            lines.next(),
            lines.next(),
            lines.next(),
            lines.next(),
        ) else {
            return None;
        };
        digest.strip_prefix(DIGEST)?;
        Some((
            PathBuf::from(path),
            Self {
                manager: manager.to_owned(),
                dart: dart.to_owned(),
                cwd: cwd.to_owned(),
                digest: digest.to_owned(),
            },
        ))
    }
}

/// Whether the kept answer at `entry` can still be served: it reads in
/// the current format, and the executable it names and the folder it was
/// asked in are there.
fn answer_stands(entry: &Path) -> bool {
    let Some((path, entry)) = std::fs::read_to_string(entry)
        .ok()
        .and_then(|text| Entry::parse(&text))
    else {
        return false;
    };
    path.exists() && Path::new(&entry.cwd).is_dir()
}

/// `$XDG_CACHE_HOME|~/.cache` + `dartq/shims`.
fn cache_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_CACHE_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|home| home.join(".cache")))
        .map(|cache| cache.join("dartq").join("shims"))
}

/// Makes `dir` (and what is missing above it) and leaves it readable by
/// this user only: an existing folder is narrowed to `0700`. The folder's
/// real path, or `None` — the folder is not used — when it cannot be
/// made, is no real folder, another user owns it, or a folder above it
/// lets another user replace it ([`replaceable`]).
fn private_dir(dir: &Path) -> Option<PathBuf> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir).ok()?;
    let metadata = std::fs::symlink_metadata(dir).ok()?;
    if !metadata.is_dir() {
        return None;
    }
    let real = std::fs::canonicalize(dir).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        // SAFETY: geteuid has no preconditions and cannot fail.
        if metadata.uid() != unsafe { libc::geteuid() } {
            return None;
        }
        if real.ancestors().skip(1).any(replaceable) {
            return None;
        }
        if metadata.mode() & 0o777 != 0o700
            && std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).is_err()
        {
            return None;
        }
    }
    Some(real)
}

/// Whether another user could rename or replace what `dir` holds: it is
/// owned by neither this user nor root, or others may write it without
/// the sticky bit (a shared `XDG_CACHE_HOME`). A folder that cannot be
/// read counts.
#[cfg(unix)]
fn replaceable(dir: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let Ok(metadata) = std::fs::metadata(dir) else {
        return true;
    };
    // SAFETY: geteuid has no preconditions and cannot fail.
    let owner = metadata.uid() == unsafe { libc::geteuid() } || metadata.uid() == 0;
    let shared = metadata.mode() & 0o022 != 0 && metadata.mode() & 0o1000 == 0;
    !owner || shared
}

/// A fresh random number (the standard library's per-process random
/// hash keys over the clock and the pid).
fn random() -> u64 {
    use std::hash::{BuildHasher as _, Hasher as _};
    let mut hasher = std::hash::RandomState::new().build_hasher();
    hasher.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos()),
    );
    hasher.write_u32(std::process::id());
    hasher.finish()
}

/// The file in the cache folder that says its kept answers are all of
/// the current format.
const SWEPT: &str = "format-2";

/// Removes, once per folder, the kept answers of the earlier format —
/// they held the managers' environment in clear — and marks the folder
/// swept.
fn sweep_old_entries(dir: &Path) {
    let marker = dir.join(SWEPT);
    if marker.exists() {
        return;
    }
    let cache = ManagerCache {
        root: dir.to_path_buf(),
    };
    for (path, _, _) in cache.files().collect::<Vec<_>>() {
        if !is_tmp(&path)
            && std::fs::read_to_string(&path)
                .ok()
                .and_then(|text| Entry::parse(&text))
                .is_none()
        {
            let _ = std::fs::remove_file(&path);
        }
    }
    let _ = write_private(&marker, "");
}

fn entry_name(dart: &Path, cwd: &Path) -> String {
    use std::hash::{Hash as _, Hasher as _};
    let mut hasher = std::hash::DefaultHasher::new();
    (dart, cwd).hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/// What a kept file holds for its entry.
#[derive(Debug, PartialEq, Eq)]
enum Kept {
    /// The executable the manager named.
    Answer(PathBuf),
    /// The manager gave no answer within a wait at least as long as this
    /// one's: why.
    Unanswered(String),
}

/// The first line of a kept silence: `?<wait in ms> <why>`.
const SILENCE: char = '?';

/// The kept answer when its entry is `entry`: the executable `file`
/// names while it is still there, or the manager's silence within
/// [`UNANSWERED_FOR`] past a wait no shorter than `timeout`. A file of
/// the earlier format is removed.
fn cached(file: &Path, entry: &Entry, timeout: Duration) -> Option<Kept> {
    let text = std::fs::read_to_string(file).ok()?;
    let Some((path, kept)) = Entry::parse(&text) else {
        let _ = std::fs::remove_file(file);
        return None;
    };
    if kept != *entry {
        return None;
    }
    let Some(silence) = path.to_str().and_then(|line| line.strip_prefix(SILENCE)) else {
        return path.exists().then_some(Kept::Answer(path));
    };
    let (waited, why) = silence.split_once(' ')?;
    let waited = Duration::from_millis(waited.parse().ok()?);
    let age = std::fs::metadata(file)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|at| at.elapsed().ok())?;
    (waited >= timeout && age < UNANSWERED_FOR).then(|| Kept::Unanswered(why.to_owned()))
}

/// Keeps the manager's silence past `timeout` under `entry`, best effort.
fn remember_unanswered(file: &Path, entry: &Entry, timeout: Duration, why: &str) {
    if why.contains(['\n', '\r']) {
        return;
    }
    let line = format!("{SILENCE}{} {why}", timeout.as_millis());
    let _ = write_private(file, &entry.render(&line));
}

/// Keeps `path` under `entry`, best effort.
fn remember(file: &Path, entry: &Entry, path: &Path) {
    let Some(path) = path.to_str().filter(|path| !path.contains(['\n', '\r'])) else {
        return;
    };
    let _ = write_private(file, &entry.render(path));
}

/// Writes `text` to `file` whole or not at all: into a new file beside it
/// ([`create_private`]), renamed in.
fn write_private(file: &Path, text: &str) -> std::io::Result<()> {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let tmp = file.with_extension(format!(
        "{}-{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let written = create_private(&tmp, text).and_then(|()| std::fs::rename(&tmp, file));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

/// Creates `file`, which must not exist, readable by this user only, and
/// writes `text` to it; a failed write leaves no file behind.
fn create_private(file: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut out = options.open(file)?;
    let written = out.write_all(text.as_bytes());
    if written.is_err() {
        let _ = std::fs::remove_file(file);
    }
    written
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// The bound on a manager a test expects to answer: a safety net no
    /// answering script reaches, however loaded the host.
    const NO_BOUND: Duration = Duration::from_secs(3600);

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("dq_sdk_root_{tag}_{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("dir");
            Self(std::fs::canonicalize(&dir).expect("real"))
        }

        fn file(&self, relative: &str, text: &str) -> PathBuf {
            let path = self.0.join(relative);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
            std::fs::write(&path, text).expect("write");
            path
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn sdk(root: &Path) -> bool {
        root.join("version").is_file()
    }

    fn shim_of(dart: &Path) -> Option<Shim> {
        shim(dart, &std::fs::canonicalize(dart).expect("real"))
    }

    /// The tool cache's `<version>/x64`, a Flutter checkout's wrapper, and
    /// a link from a `bin` folder (Homebrew, apt) into either.

    #[test]
    fn the_layouts_resolve_through_links() {
        let scratch = Scratch::new("layouts");
        let cached = scratch.file("toolcache/dart/3.14.0-296.0.dev/x64/bin/dart", "");
        scratch.file(
            "toolcache/dart/3.14.0-296.0.dev/x64/version",
            "3.14.0-296.0.dev",
        );
        assert_eq!(
            sdk_root_behind(&cached, sdk),
            Some(scratch.0.join("toolcache/dart/3.14.0-296.0.dev/x64"))
        );
        let wrapper = scratch.file("flutter/bin/dart", "");
        scratch.file("flutter/bin/cache/dart-sdk/version", "3.12.2");
        assert_eq!(
            sdk_root_behind(&wrapper, sdk),
            Some(scratch.0.join("flutter/bin/cache/dart-sdk"))
        );
        let brew = scratch.0.join("prefix/bin/dart");
        std::fs::create_dir_all(brew.parent().expect("bin")).expect("dir");
        std::os::unix::fs::symlink(&cached, &brew).expect("link");
        assert_eq!(
            sdk_root_behind(&brew, sdk),
            Some(scratch.0.join("toolcache/dart/3.14.0-296.0.dev/x64"))
        );
    }

    fn script(scratch: &Scratch, relative: &str, text: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt as _;
        let path = scratch.file(relative, text);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        path
    }

    /// A shim in no layout: the manager's `which` names the SDK — mise
    /// through the link its shim is, asdf through the script's `exec`.

    #[test]
    fn a_shim_resolves_through_its_manager() {
        let scratch = Scratch::new("shim");
        let real = scratch.file("installs/dart/3.13.7/bin/dart", "");
        scratch.file("installs/dart/3.13.7/version", "3.13.7");
        let answer = format!(
            "#!/bin/sh\n[ \"$1 $2\" = 'which dart' ] && printf '%s\\n' '{}'\n",
            real.display()
        );
        let mise = script(&scratch, "mise/bin/mise", &answer);
        let shim = scratch.0.join("mise/shims/dart");
        std::fs::create_dir_all(shim.parent().expect("shims")).expect("dir");
        std::os::unix::fs::symlink(&mise, &shim).expect("link");
        assert_eq!(
            behind(&shim, sdk, None, NO_BOUND),
            Some(scratch.0.join("installs/dart/3.13.7"))
        );
        let asdf = script(&scratch, "asdf/bin/asdf", &answer);
        let shim = script(
            &scratch,
            "asdf/shims/dart",
            &format!(
                "#!/usr/bin/env bash\n# asdf-plugin: dart 3.13.7\nexec {} exec \"dart\" \"$@\"\n",
                asdf.display()
            ),
        );
        assert_eq!(
            behind(&shim, sdk, None, NO_BOUND),
            Some(scratch.0.join("installs/dart/3.13.7"))
        );
        // A manager that names nothing (or fails) is no SDK.
        let failing = script(&scratch, "broken/bin/asdf", "#!/bin/sh\nexit 3\n");
        let broken = script(
            &scratch,
            "broken/shims/dart",
            &format!(
                "#!/bin/sh\nexec {} exec \"dart\" \"$@\"\n",
                failing.display()
            ),
        );
        assert_eq!(behind(&broken, sdk, None, NO_BOUND), None);
        // Neither a binary in no layout nor a `shims` script of another
        // kind is ever run.
        let marker = scratch.0.join("ran");
        let touch = format!("#!/bin/sh\ntouch '{}'\n", marker.display());
        let stub = script(&scratch, "tools/dart", &touch);
        assert_eq!(behind(&stub, sdk, None, NO_BOUND), None);
        let other = script(&scratch, "other/shims/dart", &touch);
        assert_eq!(
            behind(&other, sdk, None, NO_BOUND),
            None,
            "no cache, no probe"
        );
        assert!(!marker.exists(), "nothing but a manager's which is run");
    }

    /// `DARTQ_DART` naming mise's shim: the override comes back as the
    /// shim, not the `mise` binary it links to, so the manager is asked
    /// `which dart` — never `which mise` — and the SDK it names is found.
    #[test]
    fn an_override_naming_a_mise_shim_asks_for_dart() {
        let scratch = Scratch::new("override_shim");
        let real = scratch.file("installs/dart/3.13.7/bin/dart", "");
        scratch.file("installs/dart/3.13.7/version", "3.13.7");
        let asked = scratch.0.join("asked");
        let answer = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n[ \"$1 $2\" = 'which dart' ] && printf '%s\\n' '{}'\n",
            asked.display(),
            real.display()
        );
        let mise = script(&scratch, "mise/bin/mise", &answer);
        let shim = scratch.0.join("mise/shims/dart");
        std::fs::create_dir_all(shim.parent().expect("shims")).expect("dir");
        std::os::unix::fs::symlink(&mise, &shim).expect("link");
        let found = crate::resolve_in(
            &crate::DART,
            None,
            Some(shim.clone().into_os_string()),
            None,
            None,
            Vec::new(),
        );
        assert_eq!(found.as_deref(), Some(shim.as_path()), "the shim as named");
        assert_eq!(
            behind(&found.expect("found"), sdk, None, NO_BOUND),
            Some(scratch.0.join("installs/dart/3.13.7"))
        );
        assert_eq!(
            std::fs::read_to_string(&asked).expect("asked"),
            "which dart\n"
        );
    }

    /// Another manager's shim in a `shims` folder runs the probe: a new
    /// `0600` script and an empty package config in a `0700` folder of the
    /// cache, both gone after; the VM's answer names the SDK and is kept
    /// under the shim's stamp — the manager's home folder and the files
    /// named after it among it.
    #[test]
    fn another_managers_shim_runs_the_probe() {
        let scratch = Scratch::new("probe");
        let real = scratch.file("home/.proto/tools/dart/3.13.7/bin/dart", "");
        scratch.file("home/.proto/tools/dart/3.13.7/version", "3.13.7");
        let log = scratch.0.join("ran");
        let shim = script(
            &scratch,
            "home/.proto/shims/dart",
            &format!(
                "#!/bin/sh\n\
                 case \"$1\" in --packages=*) ;; *) exit 9 ;; esac\n\
                 config=\"${{1#--packages=}}\"\n\
                 {{ ls -l \"$config\" \"$2\" | cut -c1-10; ls -ld \"$(dirname \"$2\")\" | cut -c1-10; cat \"$config\"; echo; cat \"$2\"; }} >> '{}'\n\
                 printf '%s' '{}'\n",
                log.display(),
                real.display()
            ),
        );
        let project = scratch.0.join("project");
        std::fs::create_dir_all(&project).expect("dir");
        let cache = scratch.0.join("cache/dartq/shims");
        let resolve = || which(&Shim::Run, &shim, &project, Some(&cache), NO_BOUND);
        assert_eq!(shim_of(&shim), Some(Shim::Run));
        assert_eq!(resolve(), Some(real.clone()));
        let ran = std::fs::read_to_string(&log).expect("ran");
        assert!(
            ran.starts_with("-rw-------\n-rw-------\ndrwx------\n"),
            "{ran}"
        );
        assert!(
            ran.contains(r#"{"configVersion":2,"packages":[]}"#),
            "{ran}"
        );
        assert!(ran.contains("Platform.resolvedExecutable"), "{ran}");
        assert_eq!(
            std::fs::read_dir(cache.join("probe"))
                .expect("probe")
                .count(),
            0,
            "the probe's files are removed"
        );
        let runs = || {
            std::fs::read_to_string(&log)
                .expect("ran")
                .matches("drwx")
                .count()
        };
        assert_eq!(resolve(), Some(real.clone()));
        assert_eq!(runs(), 1, "kept");
        std::fs::write(project.join(".prototools"), "dart = \"3.13.7\"\n").expect("write");
        assert_eq!(resolve(), Some(real.clone()));
        assert_eq!(runs(), 2, "a file named after the manager appeared");
        std::fs::create_dir_all(scratch.0.join("home/.proto/tools/dart/3.14.0")).expect("dir");
        assert_eq!(resolve(), Some(real.clone()));
        assert_eq!(runs(), 3, "a version was installed");
        assert_eq!(resolve(), Some(real));
        assert_eq!(runs(), 3);
    }

    /// A cache folder is used only where no other user can replace it: a
    /// folder above it that others may write without the sticky bit (a
    /// shared `XDG_CACHE_HOME`) refuses it, the sticky bit (`/tmp`)
    /// admits it. Probe files take random names, so one a crashed run
    /// left behind under a reused pid never blocks the next probe.
    #[test]
    fn a_cache_under_a_shared_folder_is_not_used() {
        use std::os::unix::fs::PermissionsExt as _;
        let scratch = Scratch::new("shared");
        let shared = scratch.0.join("shared");
        std::fs::create_dir_all(&shared).expect("dir");
        let cache = shared.join("cache/dartq/shims");
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o777)).expect("chmod");
        assert_eq!(private_dir(&cache), None, "others may replace the cache");
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o1777)).expect("chmod");
        let real = std::fs::canonicalize(&cache).expect("made");
        assert_eq!(private_dir(&cache), Some(real.clone()), "the sticky bit");
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        assert_eq!(private_dir(&cache), Some(real), "a folder of this user");
        assert_ne!(random(), random(), "probe names do not repeat");
    }

    /// The manager is asked once per stamp: the kept answer stands until a
    /// version file appears or changes (here or above), or the executable
    /// it names is gone.

    #[test]
    fn a_kept_answer_stands_until_its_stamp_moves() {
        use std::os::unix::fs::PermissionsExt as _;
        let scratch = Scratch::new("kept");
        let real = scratch.file("installs/dart/3.13.7/bin/dart", "");
        let log = scratch.0.join("asked");
        let manager = script(
            &scratch,
            "bin/mise",
            &format!(
                "#!/bin/sh\necho >> '{}'\nprintf '%s\\n' '{}'\n",
                log.display(),
                real.display()
            ),
        );
        let project = scratch.0.join("up/project");
        std::fs::create_dir_all(&project).expect("dir");
        let cache = scratch.0.join("cache/dartq/shims");
        let dart = scratch.0.join("shims/dart");
        let asked = || std::fs::read_to_string(&log).map_or(0, |text| text.lines().count());
        let ask = || {
            assert_eq!(
                which(
                    &Shim::Which(manager.clone()),
                    &dart,
                    &project,
                    Some(&cache),
                    NO_BOUND
                ),
                Some(real.clone())
            );
            asked()
        };
        assert_eq!(ask(), 1);
        assert_eq!(ask(), 1, "kept");
        assert_eq!(
            std::fs::metadata(&cache)
                .expect("cache")
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        std::fs::write(project.join(".tool-versions"), "dart 3.13.7\n").expect("write");
        assert_eq!(ask(), 2, "a version file appeared");
        assert_eq!(ask(), 2);
        std::fs::write(project.join(".tool-versions"), "dart 3.13.70\n").expect("write");
        assert_eq!(ask(), 3, "a version file changed");
        std::fs::write(scratch.0.join("up/mise.toml"), "[tools]\n").expect("write");
        assert_eq!(ask(), 4, "a version file above appeared");
        std::fs::create_dir_all(scratch.0.join("up/.config/mise")).expect("dir");
        assert_eq!(ask(), 5, "a mise config folder appeared");
        std::fs::write(scratch.0.join("up/.config/mise/config.toml"), "").expect("write");
        assert_eq!(ask(), 6, "a nested mise config appeared");
        assert_eq!(ask(), 6);
        let mut expected = 6;
        for (file, why) in [
            ("up/project/.fvmrc", "an fvm pin appeared"),
            (
                "up/project/.dart-version",
                "an idiomatic version file appeared",
            ),
            ("up/mise.ci.toml", "an environment's config appeared"),
            ("up/.miserc.toml", "a .miserc.toml appeared"),
            ("up/.config/miserc.toml", "a .config/miserc.toml appeared"),
            (
                "up/.mise/conf.d/tools/mise.toml",
                "a conf.d folder fragment appeared",
            ),
        ] {
            std::fs::create_dir_all(scratch.0.join(file).parent().expect("dir")).expect("dir");
            std::fs::write(scratch.0.join(file), "").expect("write");
            expected += 1;
            assert_eq!(ask(), expected, "{why}");
            assert_eq!(ask(), expected, "{why}: kept");
        }
        // A template may run a command, and renamed config files are
        // unknown: such a config keeps nothing.
        for text in [
            "[tools]\ndart = \"{{ exec(command='cat .v') }}\"\n",
            "[settings]\noverride_config_filenames = [\"x.toml\"]\n",
        ] {
            std::fs::write(project.join("mise.toml"), text).expect("write");
            expected += 1;
            assert_eq!(ask(), expected);
            expected += 1;
            assert_eq!(ask(), expected, "not kept: {text}");
        }
        // The tree as it stood before: the answer kept then stands.
        std::fs::remove_file(project.join("mise.toml")).expect("rm");
        assert_eq!(ask(), expected, "kept again");
        std::fs::remove_file(&real).expect("rm");
        let _ = which(
            &Shim::Which(manager.clone()),
            &dart,
            &project,
            Some(&cache),
            NO_BOUND,
        );
        assert_eq!(
            asked(),
            expected + 1,
            "a vanished executable is asked again"
        );
    }

    /// `cache stats|gc`: the kept answers count; gc removes the ones no
    /// run serves again (executable or folder gone, unreadable, a month
    /// unwritten) and torn writes past an hour, and keeps the rest.
    #[test]
    fn the_kept_answers_are_counted_and_collected() {
        let scratch = Scratch::new("gc");
        let real = scratch.file("installs/dart/bin/dart", "");
        let cwd = scratch.0.join("project");
        std::fs::create_dir_all(&cwd).expect("dir");
        let cache = ManagerCache {
            root: scratch.0.join("shims"),
        };
        let entry = |name: &str, path: &Path, cwd: &Path| {
            scratch.file(
                &format!("shims/{name}"),
                &format!(
                    "{}\nmise\nshims/dart\n{}\nblake3:00\n",
                    path.display(),
                    cwd.display()
                ),
            )
        };
        let age = |path: &Path, secs: u64| {
            let file = std::fs::File::options()
                .write(true)
                .open(path)
                .expect("open");
            file.set_modified(std::time::SystemTime::now() - Duration::from_secs(secs))
                .expect("age");
        };
        entry("live", &real, &cwd);
        entry("gone", &scratch.0.join("nothing"), &cwd);
        entry("moved", &real, &scratch.0.join("nowhere"));
        age(&entry("old", &real, &cwd), 31 * 24 * 3600);
        scratch.file("shims/torn", "half");
        // The earlier format held the stamp in clear after the four lines.
        scratch.file(
            "shims/clear",
            &format!(
                "{}\nmise\nshims/dart\n{}\nMISE_GITHUB_TOKEN=secret\n",
                real.display(),
                cwd.display()
            ),
        );
        let fresh = scratch.file("shims/live.1-0.tmp", "x");
        age(&scratch.file("shims/live.1-1.tmp", "xy"), 7200);
        let (entries, bytes) = cache.usage();
        assert_eq!(entries, 6);
        let (removed, freed) = cache.gc();
        assert_eq!(removed, 5, "gone, moved, old, torn, clear");
        let (left, left_bytes) = cache.usage();
        assert_eq!(left, 1);
        assert_eq!(bytes - freed, left_bytes);
        assert!(scratch.0.join("shims/live").exists());
        assert!(fresh.exists(), "a write in flight stays");
        assert!(!scratch.0.join("shims/live.1-1.tmp").exists());
    }

    /// A kept answer holds the stamp's digest, never the managers'
    /// environment: a token in `MISE_*` stays off the disk. The folder is
    /// narrowed to `0700` (an existing one too), the file is `0600`, and a
    /// file of the earlier format — the stamp in clear — is removed on the
    /// folder's first use, its own lookup a miss.
    #[test]
    fn a_kept_answer_keeps_no_environment() {
        use std::os::unix::fs::PermissionsExt as _;
        let scratch = Scratch::new("private");
        let real = scratch.file("installs/dart/3.13.7/bin/dart", "");
        let log = scratch.0.join("asked");
        let manager = script(
            &scratch,
            "bin/mise",
            &format!(
                "#!/bin/sh\necho >> '{}'\nprintf '%s\\n' '{}'\n",
                log.display(),
                real.display()
            ),
        );
        let project = scratch.0.join("project");
        std::fs::create_dir_all(&project).expect("dir");
        let dart = scratch.0.join("shims/dart");
        let cache = scratch.0.join("cache/dartq/shims");
        std::fs::create_dir_all(&cache).expect("dir");
        std::fs::set_permissions(&cache, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let old = |name: &str| {
            scratch.file(
                &format!("cache/dartq/shims/{name}"),
                &format!(
                    "{}\n{}\n{}\n{}\nMISE_GITHUB_TOKEN=old-secret\n",
                    real.display(),
                    manager.display(),
                    dart.display(),
                    project.display()
                ),
            )
        };
        let other = old("0123456789abcdef");
        let own = old(&entry_name(&dart, &project));
        let answer = which(
            &Shim::Which(manager.clone()),
            &dart,
            &project,
            Some(&cache),
            NO_BOUND,
        );
        assert_eq!(answer, Some(real.clone()));
        assert_eq!(
            std::fs::read_to_string(&log)
                .expect("asked")
                .lines()
                .count(),
            1,
            "an earlier-format answer is a miss"
        );
        assert!(!other.exists(), "the earlier format is swept");
        let mode =
            |path: &Path| std::fs::metadata(path).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode(&cache), 0o700, "an existing folder is narrowed");
        let mut kept = 0;
        for entry in std::fs::read_dir(&cache).expect("cache") {
            let path = entry.expect("entry").path();
            let text = std::fs::read_to_string(&path).expect("read");
            assert!(!text.contains("secret"), "{}: {text}", path.display());
            assert_eq!(mode(&path), 0o600, "{}", path.display());
            kept += usize::from(path == own);
        }
        assert_eq!(kept, 1, "the answer is kept again");
        assert!(
            !std::fs::read_dir(&cache)
                .expect("cache")
                .any(|entry| is_tmp(&entry.expect("entry").path())),
            "no write is left behind"
        );
        assert_eq!(
            which(
                &Shim::Which(manager.clone()),
                &dart,
                &project,
                Some(&cache),
                NO_BOUND
            ),
            Some(real.clone())
        );
        assert_eq!(
            std::fs::read_to_string(&log)
                .expect("asked")
                .lines()
                .count(),
            1,
            "the new answer is served"
        );
        // The environment reaches the file only through the digest.
        let stamp = format!(
            "{}\nMISE_GITHUB_TOKEN=a-secret-token\n",
            manager_stamp(&manager, &dart, &project).expect("stamp")
        );
        let entry = Entry::new(&manager, &dart, &project, &stamp).expect("entry");
        remember(&own, &entry, &real);
        let text = std::fs::read_to_string(&own).expect("read");
        assert!(!text.contains("secret"), "{text}");
        let kept = |entry: &Entry| cached(&own, entry, NO_BOUND);
        assert_eq!(kept(&entry), Some(Kept::Answer(real.clone())));
        let moved =
            Entry::new(&manager, &dart, &project, "MISE_GITHUB_TOKEN=other").expect("entry");
        assert_eq!(kept(&moved), None, "another stamp's digest misses");
    }

    /// The version files an installed plugin declares: an asdf plugin's
    /// one `echo`, a vfox plugin's `legacyFilenames`; any other spelling
    /// is unknown.
    #[test]
    fn plugins_declare_their_version_files() {
        let scratch = Scratch::new("declared");
        let plugins = scratch.0.join("plugins");
        assert_eq!(declared_files(&plugins), Some(Vec::new()));
        scratch.file(
            "plugins/flutter/bin/list-legacy-filenames",
            "#!/usr/bin/env bash\n\necho .fvmrc .fvm/fvm_config.json\n",
        );
        scratch.file(
            "plugins/node/metadata.lua",
            "PLUGIN = {}\nPLUGIN.legacyFilenames = {\n    \".nvmrc\",\n    '.node-version',\n}\n",
        );
        let mut names = declared_files(&plugins).expect("declared");
        names.sort();
        assert_eq!(names, [".fvm", ".fvmrc", ".node-version", ".nvmrc"]);
        scratch.file(
            "plugins/other/bin/list-legacy-filenames",
            "#!/bin/sh\nfor f in a b; do echo \"$f\"; done\n",
        );
        assert_eq!(declared_files(&plugins), None);
    }

    /// A manager that prints its answer and closes stdout but never exits
    /// is killed at the same timeout: no answer, and no wait for its exit.
    #[test]
    fn a_manager_that_never_exits_times_out() {
        let scratch = Scratch::new("linger");
        let pid = scratch.0.join("pid");
        let manager = script(
            &scratch,
            "bin/mise",
            &format!(
                "#!/bin/sh\necho $$ > '{}'\necho /bin/dart\nexec 1>&-\nexec sleep 3600\n",
                pid.display()
            ),
        );
        let answer = ask(
            &manager,
            &scratch.0.join("shims/dart"),
            &scratch.0,
            Duration::from_millis(300),
        );
        assert_eq!(answer, None);
        // Killed and reaped before the return; one the bound stopped
        // before its first line wrote no pid.
        if let Ok(pid) = std::fs::read_to_string(&pid) {
            let pid: u32 = pid.trim().parse().expect("a pid");
            assert!(!crate::proc::alive(pid), "the manager was killed");
        }
    }

    /// A manager's silence is kept on disk under its stamp: a run that
    /// waits no longer does not ask it again, a longer wait does, and so
    /// does any wait once the stamp moves or the silence is old.
    #[test]
    fn a_silence_is_kept_until_the_stamp_moves_or_it_ages() {
        let scratch = Scratch::new("silent");
        let manager = script(
            &scratch,
            "bin/mise",
            "#!/bin/sh
exec sleep 3600
",
        );
        let project = scratch.0.join("project");
        std::fs::create_dir_all(&project).expect("dir");
        let cache = scratch.0.join("cache/dartq/shims");
        let dart = scratch.0.join("shims/dart");
        let shim = Shim::Which(manager.clone());
        let wait = Duration::from_millis(200);
        assert_eq!(which(&shim, &dart, &project, Some(&cache), wait), None);
        let cache = private_dir(&cache).expect("cache");
        let file = cache.join(entry_name(&dart, &project));
        let stamp = stamp(&shim, &dart, &project).expect("stamp");
        let entry = Entry::new(&manager, &dart, &project, &stamp).expect("entry");
        let why = unanswered_why(&dart, &project).expect("recorded");
        assert_eq!(
            cached(&file, &entry, wait),
            Some(Kept::Unanswered(why.clone()))
        );
        assert_eq!(
            cached(&file, &entry, Duration::from_millis(100)),
            Some(Kept::Unanswered(why))
        );
        assert_eq!(cached(&file, &entry, NO_BOUND), None, "a longer wait asks");
        let moved = Entry::new(&manager, &dart, &project, "other").expect("entry");
        assert_eq!(cached(&file, &moved, wait), None, "a moved stamp asks");
        let old = std::time::SystemTime::now() - UNANSWERED_FOR - Duration::from_secs(1);
        std::fs::File::options()
            .write(true)
            .open(&file)
            .and_then(|file| file.set_modified(old))
            .expect("age");
        assert_eq!(cached(&file, &entry, wait), None, "an old silence asks");
        // No collection keeps a silence: it names no executable.
        assert!(!answer_stands(&file));
    }

    /// A manager that hangs is killed at the timeout: no answer, and the
    /// lookup is not asked again in this process.
    #[test]
    fn a_hanging_manager_times_out() {
        let scratch = Scratch::new("hang");
        let log = scratch.0.join("asked");
        let manager = script(
            &scratch,
            "bin/asdf",
            &format!("#!/bin/sh\necho >> '{}'\nexec sleep 3600\n", log.display()),
        );
        let dart = scratch.0.join("shims/dart");
        let asked = || std::fs::read_to_string(&log).map_or(0, |text| text.lines().count());
        let answer = which(
            &Shim::Which(manager.clone()),
            &dart,
            &scratch.0,
            None,
            Duration::from_millis(200),
        );
        assert_eq!(answer, None);
        // The caller learns why, to say the SDK is unknown; a second
        // lookup in the process does not ask again.
        let why = unanswered_why(&dart, &scratch.0).expect("recorded");
        assert!(why.contains("gave no answer within 0.2 s"), "{why}");
        assert!(why.contains(&manager.display().to_string()), "{why}");
        let first = asked();
        assert_eq!(
            which(
                &Shim::Which(manager.clone()),
                &dart,
                &scratch.0,
                None,
                NO_BOUND
            ),
            None
        );
        assert_eq!(asked(), first, "not asked again");
        assert_eq!(unanswered_why(&dart, &scratch.0.join("elsewhere")), None);
    }
}
