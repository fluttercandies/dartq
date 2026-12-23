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
use std::time::{Duration, Instant};

/// How long the version manager may take to name the executable.
const ASK_TIMEOUT: Duration = Duration::from_secs(20);

/// The SDK root behind `dart`: the first layout root `qualifies` accepts
/// — the real binary's, else, for a version manager's shim, the one
/// behind the executable the manager names. `None` when nothing
/// qualifies.
#[must_use]
pub fn sdk_root_behind(dart: &Path, qualifies: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    let real = std::fs::canonicalize(dart).unwrap_or_else(|_| dart.to_path_buf());
    layout_root(&real, &qualifies).or_else(|| {
        let resolved = which(&manager(dart, &real)?, dart)?;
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

/// The executable `manager` names for the shim `dart` in this directory,
/// or `None` when it names none within [`ASK_TIMEOUT`].
fn which(manager: &Path, dart: &Path) -> Option<PathBuf> {
    let tool = dart.file_stem()?;
    let answer = run(Command::new(manager)
        .arg("which")
        .arg(tool)
        // Belt and braces: `which` installs nothing, whatever mise's
        // settings say.
        .env("MISE_AUTO_INSTALL", "0")
        .env("MISE_NOT_FOUND_AUTO_INSTALL", "0"))?;
    let text = String::from_utf8(answer).ok()?;
    let path = PathBuf::from(text.trim());
    path.is_absolute().then_some(path)
}

/// `command`'s stdout when it exits 0 within [`ASK_TIMEOUT`]; killed past
/// it.
fn run(command: &mut Command) -> Option<Vec<u8>> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut out = Vec::new();
                std::io::Read::read_to_end(&mut child.stdout.take()?, &mut out).ok()?;
                return status.success().then_some(out);
            }
            Ok(None) if start.elapsed() < ASK_TIMEOUT => {
                std::thread::sleep(Duration::from_millis(10));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

#[cfg(test)]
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
    #[cfg(unix)]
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

    #[cfg(unix)]
    fn script(scratch: &Scratch, relative: &str, text: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt as _;
        let path = scratch.file(relative, text);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        path
    }

    /// A shim in no layout: the manager's `which` names the SDK — mise
    /// through the link its shim is, asdf through the script's `exec`.
    #[cfg(unix)]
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
            sdk_root_behind(&shim, sdk),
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
            sdk_root_behind(&shim, sdk),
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
        assert_eq!(sdk_root_behind(&broken, sdk), None);
        // Neither a binary in no layout nor a `shims` script of another
        // kind is ever run.
        let marker = scratch.0.join("ran");
        let touch = format!("#!/bin/sh\ntouch '{}'\n", marker.display());
        let stub = script(&scratch, "tools/dart", &touch);
        assert_eq!(sdk_root_behind(&stub, sdk), None);
        let other = script(&scratch, "other/shims/dart", &touch);
        assert_eq!(sdk_root_behind(&other, sdk), None);
        assert!(!marker.exists(), "nothing but a manager's which is run");
    }
}
