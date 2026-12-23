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

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

/// How long the version manager may take to name the executable (mise
/// and asdf take about 10 ms).
const ASK_TIMEOUT: Duration = Duration::from_secs(3);

/// The SDK root behind `dart`: the first layout root `qualifies` accepts
/// — the real binary's, else, for a version manager's shim, the one
/// behind the executable the manager names. `None` when nothing
/// qualifies.
#[must_use]
pub fn sdk_root_behind(dart: &Path, qualifies: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    behind(dart, qualifies, cache_dir().as_deref())
}

fn behind(dart: &Path, qualifies: impl Fn(&Path) -> bool, cache: Option<&Path>) -> Option<PathBuf> {
    let real = std::fs::canonicalize(dart).unwrap_or_else(|_| dart.to_path_buf());
    layout_root(&real, &qualifies).or_else(|| {
        let cwd = std::env::current_dir().ok()?;
        let resolved = which(&manager(dart, &real)?, dart, &cwd, cache, ASK_TIMEOUT)?;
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

/// The version manager whose shim `dart` is: mise's shim is a link to
/// mise itself (`rtx` its former name); asdf's is a script in a `shims`
/// folder that execs asdf (`exec <asdf> exec "dart" "$@"`).
fn manager(dart: &Path, real: &Path) -> Option<PathBuf> {
    let name = real.file_stem().and_then(|name| name.to_str());
    if matches!(name, Some("mise" | "rtx")) {
        return Some(real.to_path_buf());
    }
    if dart.parent()?.file_name()? != "shims" {
        return None;
    }
    let script = std::fs::read_to_string(real).ok()?;
    script.lines().find_map(|line| {
        let mut words = line.split_whitespace();
        (words.next() == Some("exec")).then_some(())?;
        let program = words.next()?;
        (words.next() == Some("exec") && Path::new(program).file_name()? == "asdf")
            .then(|| PathBuf::from(program))
    })
}

/// The executable `manager` names for the shim `dart` in `cwd`. The
/// answer is kept in `cache` under a stamp of what can change it (see
/// [`stamp`]), so an unchanged directory asks once.
fn which(
    manager: &Path,
    dart: &Path,
    cwd: &Path,
    cache: Option<&Path>,
    timeout: Duration,
) -> Option<PathBuf> {
    let stamp = stamp(manager, dart, cwd);
    let entry = cache.map(|dir| dir.join(entry_name(dart, cwd)));
    if let Some(path) = entry.as_deref().and_then(|entry| cached(entry, &stamp)) {
        return Some(path);
    }
    let path = ask(manager, dart, cwd, timeout)?;
    if let Some(entry) = &entry {
        remember(entry, &stamp, &path);
    }
    Some(path)
}

/// `manager which <tool>` run in `cwd`: the absolute path it prints when
/// it exits 0 within `timeout`. Past it the manager is killed and stderr
/// says the shim's SDK stays unknown.
fn ask(manager: &Path, dart: &Path, cwd: &Path, timeout: Duration) -> Option<PathBuf> {
    let tool = dart.file_stem()?;
    let mut child = Command::new(manager)
        .arg("which")
        .arg(tool)
        .current_dir(cwd)
        // Belt and braces: `which` installs nothing, whatever mise's
        // settings say.
        .env("MISE_AUTO_INSTALL", "0")
        .env("MISE_NOT_FOUND_AUTO_INSTALL", "0")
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
    let answer = receive.recv_timeout(timeout);
    if !matches!(answer, Ok(Ok(_))) {
        let _ = child.kill();
    }
    let status = child.wait().ok()?;
    let out = match answer {
        Ok(Ok(out)) => out,
        Ok(Err(_)) => return None,
        Err(_) => {
            eprintln!(
                "dartq: `{} which {}` gave no answer within {} s; the SDK behind {} stays unknown (DART_SDK names one)",
                manager.display(),
                tool.to_string_lossy(),
                timeout.as_secs(),
                dart.display()
            );
            return None;
        }
    };
    if !status.success() {
        return None;
    }
    let path = PathBuf::from(String::from_utf8(out).ok()?.trim());
    path.is_absolute().then_some(path)
}

/// What a manager's answer depends on, spelled out: the manager binary,
/// the shim, the directory, the managers' environment variables, the
/// version files in the directory and every folder above it and in the
/// home folder (`.tool-versions`, `mise.toml` and its kin, `.config/mise`,
/// a `*-version` file), the global configs, and the versions installed.
/// Files are stamped by size, mtime and inode; a version file created or
/// removed changes the listing.
fn stamp(manager: &Path, dart: &Path, cwd: &Path) -> String {
    use std::fmt::Write as _;
    let mut stamp = format!(
        "{}\n{}\n{}\n",
        manager.display(),
        dart.display(),
        cwd.display()
    );
    let mut vars: Vec<(std::ffi::OsString, std::ffi::OsString)> = std::env::vars_os()
        .filter(|(name, _)| {
            name.to_str().is_some_and(|name| {
                ["MISE_", "RTX_", "ASDF_"]
                    .iter()
                    .any(|prefix| name.starts_with(prefix))
                    || ["HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME"].contains(&name)
            })
        })
        .collect();
    vars.sort();
    for (name, value) in &vars {
        let _ = writeln!(stamp, "{}={}", name.display(), value.display());
    }
    stamp_file(&mut stamp, manager);
    let tool_versions = std::env::var("ASDF_DEFAULT_TOOL_VERSIONS_FILENAME").ok();
    let home = std::env::home_dir();
    let outside = home.as_deref().filter(|home| !cwd.starts_with(home));
    for dir in cwd.ancestors().chain(outside) {
        stamp_versions(&mut stamp, dir, tool_versions.as_deref());
    }
    let var = |name: &str| std::env::var_os(name).map(PathBuf::from);
    let config = var("XDG_CONFIG_HOME").or_else(|| home.as_ref().map(|home| home.join(".config")));
    let data = var("XDG_DATA_HOME")
        .or_else(|| home.as_ref().map(|home| home.join(".local").join("share")));
    for file in [
        var("MISE_GLOBAL_CONFIG_FILE"),
        var("ASDF_CONFIG_FILE"),
        home.as_ref().map(|home| home.join(".asdfrc")),
    ]
    .into_iter()
    .flatten()
    {
        stamp_file(&mut stamp, &file);
    }
    for dir in [
        var("MISE_CONFIG_DIR").or_else(|| config.map(|config| config.join("mise"))),
        Some(PathBuf::from("/etc/mise")),
    ]
    .into_iter()
    .flatten()
    {
        stamp_tree(&mut stamp, &dir, 2);
    }
    for installs in [
        var("MISE_DATA_DIR").or_else(|| data.map(|data| data.join("mise"))),
        var("ASDF_DATA_DIR").or_else(|| home.as_ref().map(|home| home.join(".asdf"))),
    ]
    .into_iter()
    .flatten()
    {
        stamp_tree(&mut stamp, &installs.join("installs"), 1);
    }
    stamp
}

/// The version files in `dir`: their names, and the stamps of the files
/// and of the mise folders' trees.
fn stamp_versions(stamp: &mut String, dir: &Path, tool_versions: Option<&str>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut names: Vec<std::ffi::OsString> = entries
        .filter_map(|entry| Some(entry.ok()?.file_name()))
        .filter(|name| {
            name.to_str().is_some_and(|name| {
                name.contains("mise")
                    || name.contains("tool-versions")
                    || name.ends_with("-version")
                    || name == ".config"
                    || Some(name) == tool_versions
            })
        })
        .collect();
    names.sort();
    for name in names {
        let path = dir.join(&name);
        if name == ".config" {
            stamp_versions(stamp, &path, None);
        } else {
            stamp_tree(stamp, &path, 2);
        }
    }
}

/// `path`'s stamp and, `depth` levels down, its entries'.
fn stamp_tree(stamp: &mut String, path: &Path, depth: u32) {
    let is_dir = stamp_file(stamp, path);
    if !is_dir || depth == 0 {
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
        stamp_tree(stamp, &child, depth - 1);
    }
}

/// Appends `path`'s stamp line; whether it is a folder.
fn stamp_file(stamp: &mut String, path: &Path) -> bool {
    use std::fmt::Write as _;
    let _ = write!(stamp, "{}", path.display());
    let Ok(metadata) = std::fs::metadata(path) else {
        stamp.push_str(" -\n");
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
    let _ = writeln!(stamp, " {} {mtime} {inode}", metadata.len());
    metadata.is_dir()
}

/// `$XDG_CACHE_HOME|~/.cache` + `dartq/shims`.
fn cache_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_CACHE_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|home| home.join(".cache")))
        .map(|cache| cache.join("dartq").join("shims"))
}

fn entry_name(dart: &Path, cwd: &Path) -> String {
    use std::hash::{Hash as _, Hasher as _};
    let mut hasher = std::hash::DefaultHasher::new();
    (dart, cwd).hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/// The kept answer: its first line, when the rest is `stamp` and the
/// executable is still there.
fn cached(entry: &Path, stamp: &str) -> Option<PathBuf> {
    let text = std::fs::read_to_string(entry).ok()?;
    let (path, kept) = text.split_once('\n')?;
    (kept == stamp && Path::new(path).exists()).then(|| PathBuf::from(path))
}

/// Keeps `path` under `stamp`, best effort: written beside and renamed in,
/// in a folder only this user may read.
fn remember(entry: &Path, stamp: &str, path: &Path) {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let (Some(dir), Some(path)) = (entry.parent(), path.to_str()) else {
        return;
    };
    if path.contains('\n') {
        return;
    }
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    if builder.create(dir).is_err() {
        return;
    }
    let tmp = entry.with_extension(format!(
        "{}-{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let written = std::fs::write(&tmp, format!("{path}\n{stamp}"))
        .and_then(|()| std::fs::rename(&tmp, entry));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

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
            behind(&shim, sdk, None),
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
            behind(&shim, sdk, None),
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
        assert_eq!(behind(&broken, sdk, None), None);
        // Neither a binary in no layout nor a `shims` script of another
        // kind is ever run.
        let marker = scratch.0.join("ran");
        let touch = format!("#!/bin/sh\ntouch '{}'\n", marker.display());
        let stub = script(&scratch, "tools/dart", &touch);
        assert_eq!(behind(&stub, sdk, None), None);
        let other = script(&scratch, "other/shims/dart", &touch);
        assert_eq!(behind(&other, sdk, None), None);
        assert!(!marker.exists(), "nothing but a manager's which is run");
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
                which(&manager, &dart, &project, Some(&cache), ASK_TIMEOUT),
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
        std::fs::remove_file(&real).expect("rm");
        let _ = which(&manager, &dart, &project, Some(&cache), ASK_TIMEOUT);
        assert_eq!(asked(), 7, "a vanished executable is asked again");
    }

    /// A manager that hangs is killed at the timeout: no answer.

    #[test]
    fn a_hanging_manager_times_out() {
        let scratch = Scratch::new("hang");
        let manager = script(&scratch, "bin/asdf", "#!/bin/sh\nexec sleep 30\n");
        let start = std::time::Instant::now();
        let answer = which(
            &manager,
            &scratch.0.join("shims/dart"),
            &scratch.0,
            None,
            Duration::from_millis(200),
        );
        assert_eq!(answer, None);
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "{:?}",
            start.elapsed()
        );
    }
}
