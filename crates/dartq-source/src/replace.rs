//! Compare-and-replace writes: a file the tools rewrite (a fix, a rename,
//! an editor setting) is replaced only while it still holds the bytes the
//! new content was computed from, so a write that lands between the
//! caller's read and this write survives instead of being overwritten.

use std::fs;
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// What [`replace_if_unchanged`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Replaced {
    /// The file now holds the new content.
    Written,
    /// The file no longer held the expected bytes (or, for a creation, it
    /// already existed); nothing was written.
    Changed,
}

/// Replaces `path`'s content with `contents` if it still holds
/// `expected`; `expected: None` creates the file and requires it to be
/// absent.
///
/// The new content goes to a synced sibling first, the file is re-read
/// and compared byte for byte, and a rename puts the sibling in place:
/// a reader, or a crash, sees the old file or the new one. A symlink is
/// written through, and the permissions stay. A file with other hard
/// links, or owned by someone else, cannot be renamed over without
/// breaking the links or the ownership; it is compared and rewritten in
/// place through one descriptor instead. A creation links the synced
/// sibling into place, which fails when the name exists.
///
/// What no compare-then-write can exclude without the other writer's
/// cooperation is a write landing between the final comparison and the
/// rename (a system call apart), or one made through a descriptor opened
/// on the old file before the rename.
///
/// # Errors
///
/// Any I/O failure; the sibling is removed and the file left as it was.
pub fn replace_if_unchanged(
    path: &Path,
    expected: Option<&[u8]>,
    contents: &[u8],
) -> io::Result<Replaced> {
    let real = match fs::canonicalize(path) {
        Ok(real) => real,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if expected.is_some() {
                return Ok(Replaced::Changed);
            }
            path.to_path_buf()
        }
        Err(error) => return Err(error),
    };
    let parent = real.parent().unwrap_or_else(|| Path::new("."));
    let tmp = sibling(&real, parent);
    let result = (|| {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        file.write_all(contents)?;
        let Some(expected) = expected else {
            file.sync_all()?;
            return match fs::hard_link(&tmp, &real) {
                Ok(()) => Ok(Replaced::Written),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(Replaced::Changed),
                Err(error) => Err(error),
            };
        };
        let current = fs::metadata(&real)?;
        // A file this process may not write stays as it is, whatever the
        // folder allows: the open is the permission check.
        drop(fs::OpenOptions::new().write(true).open(&real)?);
        if !renamable(&current, &file.metadata()?) {
            return rewrite_in_place(&real, expected, contents);
        }
        file.set_permissions(current.permissions())?;
        file.sync_all()?;
        if fs::read(&real)? != expected {
            return Ok(Replaced::Changed);
        }
        fs::rename(&tmp, &real)?;
        Ok(Replaced::Written)
    })();
    // After a rename the sibling name is gone; every other outcome leaves
    // it behind.
    let _ = fs::remove_file(&tmp);
    result
}

/// A fresh sibling name next to `real`: the process id and a counter keep
/// concurrent writers (threads, processes) apart, `create_new` the rest.
fn sibling(real: &Path, parent: &Path) -> PathBuf {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let name = real
        .file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
    parent.join(format!(
        ".{name}.dartq-{}-{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
}

/// Whether a rename keeps what the file is: no other hard links, and the
/// owner a file this process creates gets.
#[cfg(unix)]
fn renamable(current: &fs::Metadata, ours: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    current.nlink() == 1 && current.uid() == ours.uid() && current.gid() == ours.gid()
}

#[cfg(not(unix))]
fn renamable(_: &fs::Metadata, _: &fs::Metadata) -> bool {
    true
}

/// The in-place arm: one descriptor reads, compares and rewrites.
fn rewrite_in_place(real: &Path, expected: &[u8], contents: &[u8]) -> io::Result<Replaced> {
    let mut file = fs::OpenOptions::new().read(true).write(true).open(real)?;
    let mut current = Vec::with_capacity(expected.len());
    file.read_to_end(&mut current)?;
    if current != expected {
        return Ok(Replaced::Changed);
    }
    file.rewind()?;
    file.write_all(contents)?;
    file.set_len(contents.len() as u64)?;
    file.sync_all()?;
    Ok(Replaced::Written)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dq_replace_{tag}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("dir");
        dir
    }

    fn leftovers(dir: &Path) -> Vec<String> {
        fs::read_dir(dir)
            .expect("list")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .filter(|name| name.contains(".dartq-"))
            .collect()
    }

    #[test]
    fn replaces_only_the_expected_bytes() {
        let dir = scratch("expected");
        let file = dir.join("a.dart");
        fs::write(&file, "old").expect("seed");
        assert_eq!(
            replace_if_unchanged(&file, Some(b"old"), b"new").expect("write"),
            Replaced::Written
        );
        assert_eq!(fs::read(&file).expect("read"), b"new");
        // A concurrent writer's bytes stand.
        fs::write(&file, "theirs").expect("theirs");
        assert_eq!(
            replace_if_unchanged(&file, Some(b"new"), b"mine").expect("write"),
            Replaced::Changed
        );
        assert_eq!(fs::read(&file).expect("read"), b"theirs");
        // A file deleted under us is not recreated.
        fs::remove_file(&file).expect("rm");
        assert_eq!(
            replace_if_unchanged(&file, Some(b"theirs"), b"mine").expect("write"),
            Replaced::Changed
        );
        assert!(!file.exists());
        assert!(leftovers(&dir).is_empty(), "{:?}", leftovers(&dir));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn creation_requires_absence() {
        let dir = scratch("create");
        let file = dir.join("new.dart");
        assert_eq!(
            replace_if_unchanged(&file, None, b"born").expect("create"),
            Replaced::Written
        );
        assert_eq!(fs::read(&file).expect("read"), b"born");
        assert_eq!(
            replace_if_unchanged(&file, None, b"again").expect("create"),
            Replaced::Changed
        );
        assert_eq!(fs::read(&file).expect("read"), b"born");
        assert!(leftovers(&dir).is_empty(), "{:?}", leftovers(&dir));
        fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn links_and_permissions_survive() {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        let dir = scratch("links");
        let file = dir.join("a.dart");
        fs::write(&file, "old").expect("seed");
        fs::set_permissions(&file, fs::Permissions::from_mode(0o640)).expect("chmod");
        // Through a symlink: the target changes, the link stays a link.
        let link = dir.join("link.dart");
        std::os::unix::fs::symlink(&file, &link).expect("symlink");
        assert_eq!(
            replace_if_unchanged(&link, Some(b"old"), b"new").expect("write"),
            Replaced::Written
        );
        assert!(
            fs::symlink_metadata(&link)
                .expect("lstat")
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read(&file).expect("read"), b"new");
        assert_eq!(fs::metadata(&file).expect("stat").mode() & 0o777, 0o640);
        // A second hard link keeps sharing the content.
        let hard = dir.join("hard.dart");
        fs::hard_link(&file, &hard).expect("link");
        assert_eq!(
            replace_if_unchanged(&file, Some(b"new"), b"newer!").expect("write"),
            Replaced::Written
        );
        assert_eq!(fs::read(&hard).expect("read"), b"newer!");
        assert_eq!(
            replace_if_unchanged(&file, Some(b"stale"), b"x").expect("write"),
            Replaced::Changed
        );
        assert_eq!(fs::read(&hard).expect("read"), b"newer!");
        // A read-only file is refused, not renamed over.
        let locked = dir.join("locked.dart");
        fs::write(&locked, "old").expect("seed");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o444)).expect("chmod");
        let refused = replace_if_unchanged(&locked, Some(b"old"), b"new");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o644)).expect("restore");
        assert_eq!(
            refused.expect_err("read-only").kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(fs::read(&locked).expect("read"), b"old");
        assert!(leftovers(&dir).is_empty(), "{:?}", leftovers(&dir));
        fs::remove_dir_all(&dir).ok();
    }
}
