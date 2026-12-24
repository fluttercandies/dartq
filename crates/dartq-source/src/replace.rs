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
/// written through, and the permission bits stay; on macOS so do the
/// extended attributes (a Finder tag, a quarantine mark), copied onto
/// the sibling. A rename would lose what else the file is beyond its
/// bytes — other hard links, another owner, a resource fork, extended
/// attributes elsewhere, an access control list, on macOS BSD flags
/// (`chflags hidden`), on Linux an `SELinux` context other than the one the
/// folder gives a new file, on Windows an explicit access control entry
/// or an alternate data stream — and cannot happen
/// where the folder takes no new file or the file may not be deleted;
/// such a file is compared and rewritten in place through one
/// descriptor instead, which a crash midway can leave half written. No
/// sibling is made in a folder that may keep it (one with an access
/// control list, which can deny removing what it took, or on Linux a
/// default one, which a sibling would bring the file): the file there
/// is rewritten in place, or created directly. A creation links the
/// synced sibling into place, which fails when the name exists; where
/// the file system has no hard links, it creates the name itself,
/// exclusively.
///
/// The in-place cases stay in place: other hard links share the inode a
/// rename replaces, an access control list copied onto a sibling can
/// deny that sibling's rename or removal, and a folder that takes no
/// new file has no room for one.
///
/// A renamed file is a new inode with a new creation time (macOS's
/// birthtime): what refers to the file by inode, or reads when it was
/// created, sees another file.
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
        // Windows resolves a path through its volume's final path name,
        // which some volumes (RAM disks, some network redirectors) cannot
        // give: there the file is written under the name given. The
        // verbatim `\\?\` spelling it gives otherwise serves only the calls
        // below; it is never shown or compared.
        Err(_) if cfg!(windows) => path.to_path_buf(),
        Err(error) => return Err(error),
    };
    match expected {
        Some(expected) => replace(&real, expected, contents),
        None => create(&real, contents),
    }
}

fn create(real: &Path, contents: &[u8]) -> io::Result<Replaced> {
    if !takes_siblings(real) {
        return write_new(real, contents);
    }
    let (tmp, mut file) = match sibling(real, None) {
        Ok(sibling) => sibling,
        // On Windows, a sibling this process could not delete again.
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            return write_new(real, contents);
        }
        Err(error) => return Err(error),
    };
    let result = (|| {
        file.write_all(contents)?;
        file.sync_all()?;
        linked(fs::hard_link(&tmp, real), real, contents)
    })();
    let _ = fs::remove_file(&tmp);
    result
}

/// The creation link's outcome: a file system without hard links (FAT,
/// exFAT, many network shares) creates the file under its name directly,
/// still only while the name is absent.
fn linked(linked: io::Result<()>, real: &Path, contents: &[u8]) -> io::Result<Replaced> {
    match linked {
        Ok(()) => Ok(Replaced::Written),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(Replaced::Changed),
        Err(error) if no_hard_links(&error) => write_new(real, contents),
        Err(error) => Err(error),
    }
}

fn no_hard_links(error: &io::Error) -> bool {
    use io::ErrorKind::{CrossesDevices, PermissionDenied, Unsupported};
    // Linux's FAT driver refuses a link with EPERM, macOS's with ENOTSUP.
    if matches!(
        error.kind(),
        Unsupported | PermissionDenied | CrossesDevices
    ) {
        return true;
    }
    #[cfg(unix)]
    let codes = [libc::ENOTSUP, libc::EOPNOTSUPP, libc::EMLINK];
    // ERROR_INVALID_FUNCTION, ERROR_NOT_SUPPORTED.
    #[cfg(windows)]
    let codes = [1, 50];
    #[cfg(not(any(unix, windows)))]
    let codes: [i32; 0] = [];
    error
        .raw_os_error()
        .is_some_and(|code| codes.contains(&code))
}

/// Creates `real` with `contents`, refusing an existing name; a failed
/// write removes the file it created.
fn write_new(real: &Path, contents: &[u8]) -> io::Result<Replaced> {
    let mut file = match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(real)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            return Ok(Replaced::Changed);
        }
        Err(error) => return Err(error),
    };
    let written = file.write_all(contents).and_then(|()| file.sync_all());
    if let Err(error) = written {
        drop(file);
        let _ = fs::remove_file(real);
        return Err(error);
    }
    Ok(Replaced::Written)
}

fn replace(real: &Path, expected: &[u8], contents: &[u8]) -> io::Result<Replaced> {
    // A file this process may not write stays as it is, whatever the
    // folder allows: the open is the permission check. The descriptor
    // closes before the rename, which Windows refuses over an open file.
    let (current, extra, label) = {
        let target = fs::OpenOptions::new().read(true).write(true).open(real)?;
        let current = target.metadata()?;
        let extra = extra_metadata(&target, real);
        let label = security_label(&target);
        if !single_link(&target, &current)
            || extra == Extra::Kept
            || has_flags(&current)
            || label.is_err()
            || !takes_siblings(real)
        {
            drop(target);
            return rewrite_in_place(real, expected, contents);
        }
        (current, extra, label)
    };
    let (tmp, mut file) = match sibling(real, Some(&current)) {
        Ok(sibling) => sibling,
        // The folder takes no new file; the file itself is writable.
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            return rewrite_in_place(real, expected, contents);
        }
        Err(error) => return Err(error),
    };
    let result = (|| {
        // The sibling's security label is the one the folder gives a
        // new file: the file keeps another only in place.
        if !same_owner(&current, &file.metadata()?) || security_label(&file).ok() != label.ok() {
            return rewrite_in_place(real, expected, contents);
        }
        file.write_all(contents)?;
        file.set_permissions(current.permissions())?;
        if extra == Extra::Copied && copy_attributes(real, &file).is_err() {
            return rewrite_in_place(real, expected, contents);
        }
        file.sync_all()?;
        if fs::read(real)? != expected {
            return Ok(Replaced::Changed);
        }
        renamed(fs::rename(&tmp, real), real, expected, contents)
    })();
    // After a rename the sibling name is gone; every other outcome leaves
    // it behind.
    let _ = fs::remove_file(&tmp);
    result
}

/// The rename's outcome: one the file or its folder refuses (the file
/// may not be deleted; on Windows, another program holds it open without
/// sharing its deletion) falls back to the in-place write.
fn renamed(
    renamed: io::Result<()>,
    real: &Path,
    expected: &[u8],
    contents: &[u8],
) -> io::Result<Replaced> {
    // ERROR_SHARING_VIOLATION.
    const SHARING_VIOLATION: i32 = 32;
    match renamed {
        Ok(()) => Ok(Replaced::Written),
        Err(error)
            if error.kind() == io::ErrorKind::PermissionDenied
                || (cfg!(windows) && error.raw_os_error() == Some(SHARING_VIOLATION)) =>
        {
            rewrite_in_place(real, expected, contents)
        }
        Err(error) => Err(error),
    }
}

/// A fresh sibling next to `real`: the process id and a counter keep
/// concurrent writers (threads, processes) apart, `create_new` the rest.
/// A sibling for `current` is born with no permission `current` lacks,
/// so the new content is never readable by more than the old.
fn sibling(real: &Path, current: Option<&fs::Metadata>) -> io::Result<(PathBuf, fs::File)> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let parent = real.parent().unwrap_or_else(|| Path::new("."));
    // The name is cut to keep the sibling's within the 255 bytes (or
    // characters) file systems allow; the process id and the counter
    // alone keep it apart.
    let mut name = real
        .file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
    if name.len() > 128 {
        let cut = (0..=128)
            .rev()
            .find(|&at| name.is_char_boundary(at))
            .unwrap_or(0);
        name.truncate(cut);
    }
    let tmp = parent.join(format!(
        ".{name}.dartq-{}-{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if let Some(current) = current {
        use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
        options.mode(current.permissions().mode() & 0o777);
    }
    #[cfg(not(unix))]
    let _ = current;
    // Asking for the right to delete it proves the sibling can be removed
    // again: a folder that grants its creation but not its deletion
    // refuses the creation instead.
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        const GENERIC_READ: u32 = 0x8000_0000;
        const GENERIC_WRITE: u32 = 0x4000_0000;
        const DELETE: u32 = 0x0001_0000;
        options.access_mode(GENERIC_READ | GENERIC_WRITE | DELETE);
    }
    let file = options.open(&tmp)?;
    Ok((tmp, file))
}

/// Whether a sibling of `real` may be made in its folder: one that the
/// folder lets this process remove again, and that comes out with no
/// access control entries the file lacks. macOS: a folder with an access
/// control list may deny removing what it lets in (`deny delete_child`)
/// or hand new files entries of their own, so no folder with one takes a
/// sibling. Linux: a default access control list would become the
/// file's. Windows asks for the right to delete at the sibling's
/// creation ([`sibling`]).
#[cfg(target_os = "macos")]
fn takes_siblings(real: &Path) -> bool {
    real.parent().is_some_and(|folder| !has_acl(folder))
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn takes_siblings(real: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt as _;
    let Some(Ok(folder)) = real
        .parent()
        .map(|folder| std::ffi::CString::new(folder.as_os_str().as_bytes()))
    else {
        return false;
    };
    // Safety: both strings are NUL-terminated; a null buffer of length 0
    // asks for the value's size only.
    let len = unsafe {
        libc::getxattr(
            folder.as_ptr(),
            c"system.posix_acl_default".as_ptr(),
            std::ptr::null_mut(),
            0,
        )
    };
    // No such attribute, or a file system without any: no default list.
    len < 0
        && io::Error::last_os_error()
            .raw_os_error()
            .is_some_and(|code| [libc::ENODATA, libc::ENOTSUP, libc::EOPNOTSUPP].contains(&code))
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "android")))]
fn takes_siblings(_: &Path) -> bool {
    true
}

/// Whether the file has no other hard links, which a rename would break
/// away from it. Unknown counts as more.
#[cfg(unix)]
fn single_link(_: &fs::File, current: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    current.nlink() == 1
}

#[cfg(windows)]
fn single_link(target: &fs::File, _: &fs::Metadata) -> bool {
    use std::os::windows::io::AsRawHandle as _;
    /// `BY_HANDLE_FILE_INFORMATION`.
    #[repr(C)]
    struct Information {
        attributes: u32,
        times: [u32; 6],
        volume: u32,
        size: [u32; 2],
        links: u32,
        index: [u32; 2],
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandle(
            file: *mut core::ffi::c_void,
            information: *mut Information,
        ) -> i32;
    }
    let mut information = core::mem::MaybeUninit::<Information>::zeroed();
    // Safety: the handle is open for the call, and the out pointer is
    // valid for one `Information`, which the call fills on success.
    unsafe {
        GetFileInformationByHandle(target.as_raw_handle(), information.as_mut_ptr()) != 0
            && information.assume_init().links == 1
    }
}

#[cfg(not(any(unix, windows)))]
fn single_link(_: &fs::File, _: &fs::Metadata) -> bool {
    false
}

/// Whether a file this process creates gets the file's owner, which a
/// rename keeps then.
#[cfg(unix)]
fn same_owner(current: &fs::Metadata, ours: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    current.uid() == ours.uid() && current.gid() == ours.gid()
}

#[cfg(not(unix))]
fn same_owner(_: &fs::Metadata, _: &fs::Metadata) -> bool {
    true
}

/// Whether the file carries BSD flags (`chflags hidden`, a document
/// revision's `UF_TRACKED`), which a sibling would not; macOS only.
#[cfg(target_os = "macos")]
fn has_flags(current: &fs::Metadata) -> bool {
    std::os::macos::fs::MetadataExt::st_flags(current) != 0
}

#[cfg(not(target_os = "macos"))]
fn has_flags(_: &fs::Metadata) -> bool {
    false
}

/// The file's `SELinux` context (`security.selinux`), `None` where it has
/// none or the file system keeps none; an error where it cannot be
/// read. Linux only: elsewhere `None`.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn security_label(file: &fs::File) -> io::Result<Option<Vec<u8>>> {
    use std::os::fd::AsRawFd as _;
    let fd = file.as_raw_fd();
    let get = |buf: &mut [u8]| {
        let ptr = if buf.is_empty() {
            std::ptr::null_mut()
        } else {
            buf.as_mut_ptr().cast()
        };
        // Safety: `fd` is open for the call; the name is NUL-terminated;
        // `buf` is valid for writes of its length (a null pointer with
        // length 0 asks for the size).
        let len = unsafe { libc::fgetxattr(fd, c"security.selinux".as_ptr(), ptr, buf.len()) };
        usize::try_from(len).map_err(|_| io::Error::last_os_error())
    };
    let value = get(&mut []).and_then(|len| {
        let mut value = vec![0; len];
        let len = get(&mut value)?;
        value.truncate(len);
        Ok(value)
    });
    match value {
        Ok(value) => Ok(Some(value)),
        Err(error)
            if error.raw_os_error().is_some_and(|code| {
                [libc::ENODATA, libc::ENOTSUP, libc::EOPNOTSUPP].contains(&code)
            }) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
#[expect(
    clippy::unnecessary_wraps,
    reason = "Linux reads a label that can fail"
)]
fn security_label(_: &fs::File) -> io::Result<Option<Vec<u8>>> {
    Ok(None)
}

/// The extended attributes the system gives every new file, which a
/// sibling has of its own.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "android"))]
const SYSTEM_GIVEN: [&[u8]; 2] = [b"com.apple.provenance", b"security.selinux"];

/// What a renamed sibling would not carry of the file beyond its bytes,
/// permission bits and owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Extra {
    /// Nothing.
    None,
    /// Extended attributes [`copy_attributes`] puts on the sibling.
    Copied,
    /// What only an in-place write keeps.
    Kept,
}

/// Whether the file carries extended attributes or an access control
/// list, which a renamed sibling would not. The attributes the system
/// gives every new file (macOS's `com.apple.provenance`, `security.selinux`
/// on Linux) do not count; a list that cannot be read counts. macOS
/// copies the attributes onto the sibling; Linux lists an access control
/// list among them, and a file with any is written in place.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "android"))]
fn extra_metadata(file: &fs::File, real: &Path) -> Extra {
    use std::os::fd::AsRawFd as _;
    if has_acl(real) {
        return Extra::Kept;
    }
    let fd = file.as_raw_fd();
    let list = |buf: &mut [u8]| {
        // Safety: `fd` is open for the call; `buf` is valid for writes
        // of its length (a null pointer with length 0 asks for the size).
        let ptr = if buf.is_empty() {
            std::ptr::null_mut()
        } else {
            buf.as_mut_ptr().cast()
        };
        #[cfg(target_os = "macos")]
        let len = unsafe { libc::flistxattr(fd, ptr, buf.len(), 0) };
        #[cfg(not(target_os = "macos"))]
        let len = unsafe { libc::flistxattr(fd, ptr, buf.len()) };
        usize::try_from(len).map_err(|_| io::Error::last_os_error())
    };
    let names = list(&mut []).and_then(|len| {
        let mut buf = vec![0; len];
        let len = list(&mut buf)?;
        buf.truncate(len);
        Ok(buf)
    });
    let names = match names {
        Ok(names) => names,
        Err(error) => {
            return match error.raw_os_error() {
                Some(code) if code == libc::ENOTSUP || code == libc::EOPNOTSUPP => Extra::None,
                _ => Extra::Kept,
            };
        }
    };
    let mut names = names
        .split(|&byte| byte == 0)
        .filter(|name| !name.is_empty() && !SYSTEM_GIVEN.contains(name))
        .peekable();
    if names.peek().is_none() {
        Extra::None
    } else if cfg!(target_os = "macos") && names.all(|name| name != b"com.apple.ResourceFork") {
        // A resource fork reads in pieces; the copy takes values whole.
        Extra::Copied
    } else {
        Extra::Kept
    }
}

/// An explicit access control entry (one the file did not inherit from
/// its folder) or a list that does not inherit at all, which a sibling
/// born with the folder's would drop; or an alternate data stream (a
/// downloaded file's `Zone.Identifier`), which a rename leaves behind.
/// What cannot be read counts.
#[cfg(windows)]
fn extra_metadata(_: &fs::File, real: &Path) -> Extra {
    if windows::explicit_access(real) || windows::named_streams(real) {
        Extra::Kept
    } else {
        Extra::None
    }
}

#[cfg(not(any(
    target_os = "macos",
    target_os = "linux",
    target_os = "android",
    windows
)))]
fn extra_metadata(_: &fs::File, _: &Path) -> Extra {
    Extra::None
}

/// Copies `real`'s extended attributes onto the sibling `tmp`, byte for
/// byte (`copyfile` rewrites a quarantine mark's fields), all but the
/// ones the system gave each file itself.
#[cfg(target_os = "macos")]
fn copy_attributes(real: &Path, tmp: &fs::File) -> io::Result<()> {
    use std::os::fd::AsRawFd as _;
    use std::os::unix::ffi::OsStrExt as _;
    let path = std::ffi::CString::new(real.as_os_str().as_bytes())?;
    let sized = |len: isize| usize::try_from(len).map_err(|_| io::Error::last_os_error());
    // Safety: `path` is NUL-terminated; a null buffer asks for the size.
    let len = sized(unsafe { libc::listxattr(path.as_ptr(), std::ptr::null_mut(), 0, 0) })?;
    let mut names = vec![0u8; len];
    // Safety: `names` is valid for writes of its length.
    let len = sized(unsafe { libc::listxattr(path.as_ptr(), names.as_mut_ptr().cast(), len, 0) })?;
    names.truncate(len);
    for name in names.split(|&byte| byte == 0) {
        if name.is_empty() || SYSTEM_GIVEN.contains(&name) {
            continue;
        }
        let name = std::ffi::CString::new(name)?;
        // Safety: both strings are NUL-terminated; a null buffer asks for
        // the value's size, then `value` is valid for writes of it.
        let len = sized(unsafe {
            libc::getxattr(path.as_ptr(), name.as_ptr(), std::ptr::null_mut(), 0, 0, 0)
        })?;
        let mut value = vec![0u8; len];
        let len = sized(unsafe {
            libc::getxattr(
                path.as_ptr(),
                name.as_ptr(),
                value.as_mut_ptr().cast(),
                len,
                0,
                0,
            )
        })?;
        // Safety: the descriptor is open; `value` holds `len` bytes.
        if unsafe {
            libc::fsetxattr(
                tmp.as_raw_fd(),
                name.as_ptr(),
                value.as_ptr().cast(),
                len,
                0,
                0,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn copy_attributes(_: &Path, _: &fs::File) -> io::Result<()> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

/// macOS keeps a file's access control list outside its listed extended
/// attributes; Linux lists it among them. A list that cannot be read
/// counts. (`copyfile`'s check counts a quarantine mark as a list.)
#[cfg(target_os = "macos")]
fn has_acl(real: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt as _;
    const ACL_TYPE_EXTENDED: u32 = 0x100;
    const ACL_FIRST_ENTRY: i32 = 0;
    unsafe extern "C" {
        fn acl_get_file(path: *const libc::c_char, kind: u32) -> *mut libc::c_void;
        fn acl_get_entry(acl: *mut libc::c_void, id: i32, entry: *mut *mut libc::c_void) -> i32;
        fn acl_free(object: *mut libc::c_void) -> i32;
    }
    let Ok(path) = std::ffi::CString::new(real.as_os_str().as_bytes()) else {
        return true;
    };
    // Safety: `path` is NUL-terminated; the list the call returns is
    // freed once below.
    let acl = unsafe { acl_get_file(path.as_ptr(), ACL_TYPE_EXTENDED) };
    if acl.is_null() {
        return io::Error::last_os_error().raw_os_error() != Some(libc::ENOENT);
    }
    let mut entry = std::ptr::null_mut();
    // Safety: `acl` is the live list; `entry` receives a pointer into it.
    let any = unsafe { acl_get_entry(acl, ACL_FIRST_ENTRY, &raw mut entry) } == 0;
    // Safety: `acl` came from `acl_get_file` and is freed once.
    unsafe { acl_free(acl) };
    any
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn has_acl(_: &Path) -> bool {
    false
}

#[cfg(windows)]
mod windows {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt as _;
    use std::path::Path;

    const DACL_SECURITY_INFORMATION: u32 = 0x4;
    const SE_DACL_PROTECTED: u16 = 0x1000;
    const INHERITED_ACE: u8 = 0x10;
    const ERROR_INSUFFICIENT_BUFFER: i32 = 122;
    const ERROR_HANDLE_EOF: i32 = 38;
    const ERROR_INVALID_FUNCTION: i32 = 1;
    const ERROR_NOT_SUPPORTED: i32 = 50;

    /// `ACE_HEADER`.
    #[repr(C)]
    struct AceHeader {
        kind: u8,
        flags: u8,
        size: u16,
    }

    /// `WIN32_FIND_STREAM_DATA`.
    #[repr(C)]
    struct StreamData {
        size: i64,
        name: [u16; 296],
    }

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn GetFileSecurityW(
            name: *const u16,
            requested: u32,
            descriptor: *mut c_void,
            length: u32,
            needed: *mut u32,
        ) -> i32;
        fn GetSecurityDescriptorControl(
            descriptor: *const c_void,
            control: *mut u16,
            revision: *mut u32,
        ) -> i32;
        fn GetSecurityDescriptorDacl(
            descriptor: *const c_void,
            present: *mut i32,
            dacl: *mut *mut c_void,
            defaulted: *mut i32,
        ) -> i32;
        fn GetAclInformation(acl: *const c_void, info: *mut u32, length: u32, class: u32) -> i32;
        fn GetAce(acl: *const c_void, index: u32, ace: *mut *mut c_void) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn FindFirstStreamW(
            name: *const u16,
            level: u32,
            data: *mut StreamData,
            flags: u32,
        ) -> *mut c_void;
        fn FindNextStreamW(find: *mut c_void, data: *mut StreamData) -> i32;
        fn FindClose(find: *mut c_void) -> i32;
    }

    fn wide(path: &Path) -> Vec<u16> {
        path.as_os_str().encode_wide().chain(Some(0)).collect()
    }

    fn last_error() -> Option<i32> {
        std::io::Error::last_os_error().raw_os_error()
    }

    /// Whether `path`'s DACL holds an entry it did not inherit, or does
    /// not inherit at all; unreadable counts.
    pub(super) fn explicit_access(path: &Path) -> bool {
        let name = wide(path);
        let mut needed = 0u32;
        // Safety: a null buffer of length 0 asks for the size in `needed`.
        let sized = unsafe {
            GetFileSecurityW(
                name.as_ptr(),
                DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                0,
                &raw mut needed,
            )
        };
        if sized != 0 || last_error() != Some(ERROR_INSUFFICIENT_BUFFER) {
            return true;
        }
        // u64 words keep the descriptor aligned for the reads below.
        let mut buffer = vec![0u64; (needed as usize).div_ceil(8)];
        let descriptor = buffer.as_mut_ptr().cast::<c_void>();
        // Safety: `descriptor` is valid for `needed` bytes.
        if unsafe {
            GetFileSecurityW(
                name.as_ptr(),
                DACL_SECURITY_INFORMATION,
                descriptor,
                needed,
                &raw mut needed,
            )
        } == 0
        {
            return true;
        }
        let (mut control, mut revision) = (0u16, 0u32);
        // Safety: `descriptor` holds the descriptor the call filled.
        if unsafe { GetSecurityDescriptorControl(descriptor, &raw mut control, &raw mut revision) }
            == 0
            || control & SE_DACL_PROTECTED != 0
        {
            return true;
        }
        let (mut present, mut defaulted) = (0i32, 0i32);
        let mut dacl = std::ptr::null_mut();
        // Safety: as above; `dacl` points into `buffer` on success.
        if unsafe {
            GetSecurityDescriptorDacl(
                descriptor,
                &raw mut present,
                &raw mut dacl,
                &raw mut defaulted,
            )
        } == 0
        {
            return true;
        }
        if present == 0 {
            return false;
        }
        if dacl.is_null() {
            // A null DACL, which grants everyone everything, is the
            // file's own: a sibling gets the folder's.
            return true;
        }
        // `ACL_SIZE_INFORMATION`: the entry count, then two byte counts.
        let mut size = [0u32; 3];
        // Safety: `dacl` is a valid ACL; `size` is the class-2 struct.
        if unsafe { GetAclInformation(dacl, size.as_mut_ptr(), 12, 2) } == 0 {
            return true;
        }
        (0..size[0]).any(|index| {
            let mut ace = std::ptr::null_mut();
            // Safety: `index` is below the ACL's entry count; every entry
            // opens with an `ACE_HEADER`.
            unsafe {
                GetAce(dacl, index, &raw mut ace) == 0
                    || (*ace.cast::<AceHeader>()).flags & INHERITED_ACE == 0
            }
        })
    }

    /// Whether `path` has a stream besides its unnamed data (`::$DATA`);
    /// a file system with no streams has none, any other failure counts.
    pub(super) fn named_streams(path: &Path) -> bool {
        let name = wide(path);
        let mut data = StreamData {
            size: 0,
            name: [0; 296],
        };
        // Safety: `name` is NUL-terminated; `data` is a valid out struct
        // for the standard information level (0).
        let find = unsafe { FindFirstStreamW(name.as_ptr(), 0, &raw mut data, 0) };
        if find as isize == -1 {
            return !matches!(
                last_error(),
                Some(ERROR_HANDLE_EOF | ERROR_INVALID_FUNCTION | ERROR_NOT_SUPPORTED)
            );
        }
        let unnamed: Vec<u16> = "::$DATA".encode_utf16().collect();
        let named = loop {
            let len = data.name.iter().position(|&unit| unit == 0).unwrap_or(296);
            if data.name[..len] != unnamed[..] {
                break true;
            }
            // Safety: `find` is the open search handle.
            if unsafe { FindNextStreamW(find, &raw mut data) } == 0 {
                break last_error() != Some(ERROR_HANDLE_EOF);
            }
        };
        // Safety: `find` is open and closed once.
        unsafe { FindClose(find) };
        named
    }
}

/// The in-place arm: one descriptor reads, compares and rewrites. A
/// crash during the write can leave the file half written; the content
/// is complete in memory, so that window is the one write.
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
        #[cfg(unix)]
        let inode = std::os::unix::fs::MetadataExt::ino(&fs::metadata(&file).expect("stat"));
        assert_eq!(
            replace_if_unchanged(&file, Some(b"old"), b"new").expect("write"),
            Replaced::Written
        );
        assert_eq!(fs::read(&file).expect("read"), b"new");
        // A plain file is replaced by the rename, not rewritten in place.
        #[cfg(unix)]
        assert_ne!(
            std::os::unix::fs::MetadataExt::ino(&fs::metadata(&file).expect("stat")),
            inode
        );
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
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).expect("chmod");
        // The sibling is born private: its mode is the file's (the umask
        // only narrows it), before any byte of the new content lands.
        let (tmp, born) =
            sibling(&file, Some(&fs::metadata(&file).expect("stat"))).expect("sibling");
        assert_eq!(born.metadata().expect("stat").mode() & 0o777, 0o600);
        drop(born);
        fs::remove_file(tmp).expect("rm");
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

    /// Sets the extended attribute `name` on `path`; `false` where the
    /// file system takes none.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn set_xattr(path: &Path, name: &str) -> bool {
        use std::os::unix::ffi::OsStrExt as _;
        let path = std::ffi::CString::new(path.as_os_str().as_bytes()).expect("path");
        let name = std::ffi::CString::new(name).expect("name");
        // Safety: both strings are NUL-terminated; the value is 3 bytes.
        #[cfg(target_os = "macos")]
        let set = unsafe {
            libc::setxattr(
                path.as_ptr(),
                name.as_ptr(),
                b"tag".as_ptr().cast(),
                3,
                0,
                0,
            )
        };
        #[cfg(target_os = "linux")]
        let set =
            unsafe { libc::setxattr(path.as_ptr(), name.as_ptr(), b"tag".as_ptr().cast(), 3, 0) };
        set == 0
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn get_xattr(path: &Path, name: &str) -> Option<Vec<u8>> {
        use std::os::unix::ffi::OsStrExt as _;
        let path = std::ffi::CString::new(path.as_os_str().as_bytes()).expect("path");
        let name = std::ffi::CString::new(name).expect("name");
        let mut value = [0u8; 16];
        // Safety: both strings are NUL-terminated; `value` is writable.
        #[cfg(target_os = "macos")]
        let len = unsafe {
            libc::getxattr(
                path.as_ptr(),
                name.as_ptr(),
                value.as_mut_ptr().cast(),
                value.len(),
                0,
                0,
            )
        };
        #[cfg(target_os = "linux")]
        let len = unsafe {
            libc::getxattr(
                path.as_ptr(),
                name.as_ptr(),
                value.as_mut_ptr().cast(),
                value.len(),
            )
        };
        usize::try_from(len).ok().map(|len| value[..len].to_vec())
    }

    /// A file with BSD flags (`chflags hidden`) is written in place: the
    /// flags, the inode and the creation time stay.
    #[cfg(target_os = "macos")]
    #[test]
    fn bsd_flags_survive() {
        use std::os::macos::fs::MetadataExt as _;
        let dir = scratch("flags");
        let file = dir.join("a.dart");
        fs::write(&file, "old").expect("seed");
        let hidden = std::process::Command::new("chflags")
            .arg("hidden")
            .arg(&file)
            .status()
            .expect("chflags");
        assert!(hidden.success());
        let before = fs::metadata(&file).expect("stat");
        assert_ne!(before.st_flags(), 0);
        assert_eq!(
            replace_if_unchanged(&file, Some(b"old"), b"new").expect("write"),
            Replaced::Written
        );
        let after = fs::metadata(&file).expect("stat");
        assert_eq!(fs::read(&file).expect("read"), b"new");
        assert_eq!(after.st_flags(), before.st_flags());
        assert_eq!(after.st_ino(), before.st_ino());
        assert_eq!(after.st_birthtime(), before.st_birthtime());
        assert_eq!(
            replace_if_unchanged(&file, Some(b"old"), b"other").expect("write"),
            Replaced::Changed,
            "compared like any other"
        );
        assert_eq!(leftovers(&dir), Vec::<String>::new());
        fs::remove_dir_all(&dir).ok();
    }

    /// The file and a new sibling in its folder read the same `SELinux`
    /// context, or none (no `SELinux`, a file system without labels): the
    /// rename then keeps the file's.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_sibling_reads_the_folders_label() {
        let dir = scratch("label");
        let file = dir.join("a.dart");
        fs::write(&file, "old").expect("seed");
        let label =
            |path: &Path| security_label(&fs::File::open(path).expect("open")).expect("label");
        let sibling = dir.join("b.dart");
        fs::write(&sibling, "").expect("sibling");
        assert_eq!(label(&file), label(&sibling));
        fs::remove_dir_all(&dir).ok();
    }

    /// A file with an extended attribute keeps it: macOS copies it onto
    /// the renamed sibling, elsewhere the write goes in place (the inode
    /// stays), compared like any other.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn extended_attributes_survive() {
        use std::os::unix::fs::MetadataExt as _;
        let name = if cfg!(target_os = "macos") {
            "com.example.tag"
        } else {
            "user.dartq-test"
        };
        let dir = scratch("xattr");
        let file = dir.join("a.dart");
        fs::write(&file, "old").expect("seed");
        if !set_xattr(&file, name) {
            eprintln!("no extended attributes on this file system; skipped");
            fs::remove_dir_all(&dir).ok();
            return;
        }
        // A download's quarantine mark, which `copyfile` handles apart.
        #[cfg(target_os = "macos")]
        let quarantined = std::process::Command::new("xattr")
            .args(["-w", "com.apple.quarantine", "0081;5f000000;dartq;"])
            .arg(&file)
            .status()
            .expect("xattr")
            .success();
        let inode = fs::metadata(&file).expect("stat").ino();
        assert_eq!(
            replace_if_unchanged(&file, Some(b"old"), b"new").expect("write"),
            Replaced::Written
        );
        assert_eq!(fs::read(&file).expect("read"), b"new");
        assert_eq!(get_xattr(&file, name).as_deref(), Some(b"tag".as_slice()));
        #[cfg(target_os = "macos")]
        if quarantined {
            let mark = std::process::Command::new("xattr")
                .args(["-p", "com.apple.quarantine"])
                .arg(&file)
                .output()
                .expect("xattr");
            assert_eq!(
                String::from_utf8_lossy(&mark.stdout).trim(),
                "0081;5f000000;dartq;"
            );
        }
        assert_eq!(
            fs::metadata(&file).expect("stat").ino() == inode,
            cfg!(not(target_os = "macos")),
            "renamed on macOS, in place elsewhere"
        );
        assert_eq!(
            replace_if_unchanged(&file, Some(b"old"), b"x").expect("write"),
            Replaced::Changed
        );
        assert_eq!(fs::read(&file).expect("read"), b"new");
        assert!(leftovers(&dir).is_empty(), "{:?}", leftovers(&dir));
        fs::remove_dir_all(&dir).ok();
    }

    /// A file whose access control list denies its deletion (which a
    /// rename over it is) is written in place, the list kept.
    #[cfg(target_os = "macos")]
    #[test]
    fn access_control_lists_survive() {
        let dir = scratch("acl");
        let file = dir.join("a.dart");
        fs::write(&file, "old").expect("seed");
        let chmod = |args: &[&str]| {
            let status = std::process::Command::new("chmod")
                .args(args)
                .arg(&file)
                .status()
                .expect("chmod");
            assert!(status.success(), "chmod {args:?}");
        };
        chmod(&["+a", "everyone deny delete"]);
        let written = replace_if_unchanged(&file, Some(b"old"), b"new");
        let kept = has_acl(&file);
        chmod(&["-N"]);
        assert_eq!(written.expect("write"), Replaced::Written);
        assert!(kept, "the list stays");
        assert_eq!(fs::read(&file).expect("read"), b"new");
        assert!(!has_acl(&file), "a file without a list reads as one");
        assert!(leftovers(&dir).is_empty(), "{:?}", leftovers(&dir));
        fs::remove_dir_all(&dir).ok();
    }

    /// A folder whose access control list lets a file in but not out
    /// (`deny delete_child`) gets no sibling it would keep: a rewrite goes
    /// in place, a creation is made directly.
    #[cfg(target_os = "macos")]
    #[test]
    fn folder_denying_removal_keeps_no_sibling() {
        use std::os::unix::fs::MetadataExt as _;
        let dir = scratch("nodelete");
        let file = dir.join("a.dart");
        fs::write(&file, "old").expect("seed");
        let inode = fs::metadata(&file).expect("stat").ino();
        let chmod = |args: &[&str]| {
            let status = std::process::Command::new("chmod")
                .args(args)
                .arg(&dir)
                .status()
                .expect("chmod");
            assert!(status.success(), "chmod {args:?}");
        };
        chmod(&["+a", "everyone deny delete_child"]);
        let written = replace_if_unchanged(&file, Some(b"old"), b"new");
        let stale = replace_if_unchanged(&file, Some(b"old"), b"x");
        let created = replace_if_unchanged(&dir.join("b.dart"), None, b"born");
        let left = leftovers(&dir);
        chmod(&["-N"]);
        assert_eq!(written.expect("write"), Replaced::Written);
        assert_eq!(stale.expect("write"), Replaced::Changed);
        assert_eq!(created.expect("create"), Replaced::Written);
        assert_eq!(fs::read(&file).expect("read"), b"new");
        assert_eq!(fs::metadata(&file).expect("stat").ino(), inode);
        assert_eq!(fs::read(dir.join("b.dart")).expect("read"), b"born");
        assert!(left.is_empty(), "{left:?}");
        fs::remove_dir_all(&dir).ok();
    }

    /// A writable file in a folder that takes no new file is written in
    /// place.
    #[cfg(unix)]
    #[test]
    fn read_only_folder_writes_in_place() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = scratch("rofolder");
        let file = dir.join("a.dart");
        fs::write(&file, "old").expect("seed");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).expect("chmod");
        let written = replace_if_unchanged(&file, Some(b"old"), b"new");
        let stale = replace_if_unchanged(&file, Some(b"old"), b"x");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).expect("restore");
        assert_eq!(written.expect("write"), Replaced::Written);
        assert_eq!(stale.expect("write"), Replaced::Changed);
        assert_eq!(fs::read(&file).expect("read"), b"new");
        assert!(leftovers(&dir).is_empty(), "{:?}", leftovers(&dir));
        fs::remove_dir_all(&dir).ok();
    }

    /// A rename refused for want of permission writes in place, after the
    /// same comparison.
    #[test]
    fn refused_rename_writes_in_place() {
        let dir = scratch("refused");
        let file = dir.join("a.dart");
        fs::write(&file, "old").expect("seed");
        let refused = || Err(io::Error::from(io::ErrorKind::PermissionDenied));
        assert_eq!(
            renamed(refused(), &file, b"old", b"new").expect("write"),
            Replaced::Written
        );
        assert_eq!(fs::read(&file).expect("read"), b"new");
        assert_eq!(
            renamed(refused(), &file, b"old", b"x").expect("write"),
            Replaced::Changed
        );
        assert_eq!(fs::read(&file).expect("read"), b"new");
        let other = renamed(Err(io::Error::other("disk")), &file, b"new", b"x");
        assert_eq!(other.expect_err("other").kind(), io::ErrorKind::Other);
        fs::remove_dir_all(&dir).ok();
    }

    /// A file system without hard links still creates the file, still
    /// only while the name is absent, and leaves no sibling behind.
    #[test]
    fn creation_without_hard_links() {
        let dir = scratch("nolinks");
        let file = dir.join("new.dart");
        let unsupported = || Err(io::Error::from(io::ErrorKind::Unsupported));
        assert_eq!(
            linked(unsupported(), &file, b"born").expect("create"),
            Replaced::Written
        );
        assert_eq!(fs::read(&file).expect("read"), b"born");
        assert_eq!(
            linked(unsupported(), &file, b"again").expect("create"),
            Replaced::Changed
        );
        assert_eq!(fs::read(&file).expect("read"), b"born");
        #[cfg(unix)]
        for code in [libc::EPERM, libc::ENOTSUP, libc::EOPNOTSUPP, libc::EXDEV] {
            assert!(no_hard_links(&io::Error::from_raw_os_error(code)), "{code}");
        }
        assert!(!no_hard_links(&io::Error::other("disk")));
        let other = linked(Err(io::Error::other("disk")), &dir.join("x.dart"), b"x");
        assert_eq!(other.expect_err("other").kind(), io::ErrorKind::Other);
        assert!(!dir.join("x.dart").exists());
        assert!(leftovers(&dir).is_empty(), "{:?}", leftovers(&dir));
        fs::remove_dir_all(&dir).ok();
    }

    /// A name at the file systems' 255-character limit still gets a
    /// sibling.
    #[test]
    fn longest_names_get_a_sibling() {
        let dir = scratch("longname");
        let file = dir.join(format!("{}.dart", "a".repeat(250)));
        assert_eq!(
            replace_if_unchanged(&file, None, b"born").expect("create"),
            Replaced::Written
        );
        assert_eq!(
            replace_if_unchanged(&file, Some(b"born"), b"grown").expect("write"),
            Replaced::Written
        );
        assert_eq!(fs::read(&file).expect("read"), b"grown");
        assert!(leftovers(&dir).is_empty(), "{:?}", leftovers(&dir));
        fs::remove_dir_all(&dir).ok();
    }
}
