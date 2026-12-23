//! The Dart SDK root behind a `dart` executable, whatever installed it.
//!
//! The executable's real path (symbolic links resolved) sits in one of two
//! layouts: a plain SDK's `<sdk>/bin/dart` — the archive, setup-dart's
//! tool cache (`…/dart/<version>/x64`), Homebrew's `libexec`, apt's
//! `/usr/lib/dart`, both reached through links from a `bin` folder on
//! `PATH` — or Flutter's wrapper script `<flutter>/bin/dart`, whose SDK
//! sits at `<flutter>/bin/cache/dart-sdk` (a Flutter checkout, fvm, the
//! Flutter snap's checkout). A version manager's shim (asdf's script in a
//! `shims` folder, mise's link to its own binary there) is in neither:
//! which SDK it runs depends on the directory it runs in, so the only
//! exact answer is the VM's own, `Platform.resolvedExecutable` of a
//! one-line script run through the shim. It is asked only of a shim — a
//! VM start costs a few hundred milliseconds, and any other binary in no
//! layout is no SDK dartq can name.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// How long the shim's VM may take to answer.
const ASK_TIMEOUT: Duration = Duration::from_secs(20);

/// The SDK root behind `dart`: the first layout root `qualifies` accepts
/// — the real binary's, else, for a binary in no layout, the one behind
/// the executable the VM reports running. `None` when nothing qualifies.
#[must_use]
pub fn sdk_root_behind(dart: &Path, qualifies: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    let real = std::fs::canonicalize(dart).unwrap_or_else(|_| dart.to_path_buf());
    layout_root(&real, &qualifies).or_else(|| {
        if !is_shim(dart, &real) {
            return None;
        }
        let resolved = resolved_executable(dart)?;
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

/// Whether `dart` is a version manager's shim: it sits in a `shims`
/// folder (asdf, mise) or resolves to the manager's own binary.
fn is_shim(dart: &Path, real: &Path) -> bool {
    let named = |path: &Path, names: &[&str]| {
        path.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| names.contains(&name))
    };
    dart.parent().is_some_and(|dir| named(dir, &["shims"])) || named(real, &["mise", "rtx", "asdf"])
}

/// The executable the VM `dart` starts reports running, or `None` when it
/// does not run a script within [`ASK_TIMEOUT`].
fn resolved_executable(dart: &Path) -> Option<PathBuf> {
    let script = std::env::temp_dir().join(format!(
        "dartq-resolved-executable-{}.dart",
        std::process::id()
    ));
    std::fs::write(
        &script,
        "import 'dart:io';\nvoid main() => stdout.write(Platform.resolvedExecutable);\n",
    )
    .ok()?;
    let answer = run(Command::new(dart).arg(&script));
    let _ = std::fs::remove_file(&script);
    let text = String::from_utf8(answer?).ok()?;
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

    /// A shim in no layout: the VM's answer names the SDK.
    #[cfg(unix)]
    #[test]
    fn a_shim_resolves_through_the_vm() {
        use std::os::unix::fs::PermissionsExt as _;
        let scratch = Scratch::new("shim");
        let real = scratch.file("installs/dart/3.13.7/bin/dart", "");
        scratch.file("installs/dart/3.13.7/version", "3.13.7");
        let shim = scratch.file(
            "shims/dart",
            &format!("#!/bin/sh\nprintf '%s' '{}'\n", real.display()),
        );
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        assert_eq!(
            sdk_root_behind(&shim, sdk),
            Some(scratch.0.join("installs/dart/3.13.7"))
        );
        // A shim that answers nothing (or fails) is no SDK, and a binary
        // in no layout that is no shim is never run.
        let broken = scratch.file("broken/shims/dart", "#!/bin/sh\nexit 3\n");
        std::fs::set_permissions(&broken, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        assert_eq!(sdk_root_behind(&broken, sdk), None);
        let marker = scratch.0.join("ran");
        let stub = scratch.file(
            "tools/dart",
            &format!("#!/bin/sh\ntouch '{}'\n", marker.display()),
        );
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        assert_eq!(sdk_root_behind(&stub, sdk), None);
        assert!(!marker.exists(), "a binary that is no shim is not run");
    }
}
