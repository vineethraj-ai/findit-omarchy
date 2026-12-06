//! Paths at or over `PATH_MAX` (1024 bytes on macOS). APFS allows deeper
//! trees, reachable only relatively (M2-108); a path-based syscall on such a
//! path fails with `ENAMETOOLONG`. These helpers open the parent directory one
//! `openat` per chunk of components, then work on the leaf relative to it.
use std::ffi::CString;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

/// Paths shorter than this use path-based calls directly (as `walk.rs`).
pub const DIRECT_MAX: usize = 1000;

fn openat(dir: Option<&OwnedFd>, name: &[u8], flags: libc::c_int) -> io::Result<OwnedFd> {
    let c_name = CString::new(name).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    let at = dir.map_or(libc::AT_FDCWD, |d| d.as_raw_fd());
    // SAFETY: `c_name` is NUL-terminated and `at` is a live descriptor or
    // AT_FDCWD; a returned descriptor is owned by exactly one OwnedFd.
    let fd = unsafe { libc::openat(at, c_name.as_ptr(), flags | libc::O_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` was just returned by openat and is not owned elsewhere.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Opens directory `path` (absolute) one chunk of components at a time; the
/// last component is not followed if it is a symlink.
pub fn open_dir(path: &[u8]) -> io::Result<OwnedFd> {
    let last = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW;
    let mid = libc::O_RDONLY | libc::O_DIRECTORY;
    let mut fd: Option<OwnedFd> = None;
    let mut rest = path;
    while !rest.is_empty() {
        let (chunk, tail) = if rest.len() < DIRECT_MAX {
            (rest, &b""[..])
        } else {
            let cut = rest[..DIRECT_MAX]
                .iter()
                .rposition(|&c| c == b'/')
                .filter(|&i| i > 0)
                .ok_or_else(|| io::Error::from_raw_os_error(libc::ENAMETOOLONG))?;
            (&rest[..cut], &rest[cut + 1..])
        };
        let flags = if tail.is_empty() { last } else { mid };
        fd = Some(openat(fd.as_ref(), chunk, flags)?);
        rest = tail;
    }
    fd.ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
}

/// Opens the leaf of `path` for metadata/attribute reads without following
/// it: a regular file or folder read-only and non-blocking, a symlink itself
/// (`O_SYMLINK`). Never reads file data.
pub fn open_leaf_nofollow(path: &[u8]) -> io::Result<File> {
    let cut = path
        .iter()
        .rposition(|&b| b == b'/')
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    let parent = open_dir(if cut == 0 { &path[..1] } else { &path[..cut] })?;
    let name = &path[cut + 1..];
    let flags = libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOCTTY;
    match openat(Some(&parent), name, flags | libc::O_NOFOLLOW) {
        Ok(fd) => Ok(File::from(fd)),
        #[cfg(target_os = "macos")]
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => Ok(File::from(openat(
            Some(&parent),
            name,
            flags | libc::O_SYMLINK,
        )?)),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CStr;
    use std::io::Write;
    use std::os::unix::ffi::OsStrExt;

    fn open_root(root: &std::path::Path) -> OwnedFd {
        let root_c = CString::new(root.as_os_str().as_bytes()).unwrap();
        // SAFETY: `root_c` is NUL-terminated; a returned descriptor is owned by
        // exactly one OwnedFd.
        let fd = unsafe {
            libc::open(
                root_c.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        assert!(
            fd >= 0,
            "open {}: {}",
            root.display(),
            io::Error::last_os_error()
        );
        // SAFETY: `fd` was just returned by open and is not owned elsewhere.
        unsafe { OwnedFd::from_raw_fd(fd) }
    }

    /// `root/deeplevel/…` past PATH_MAX, built relatively: one held `openat`
    /// and one `mkdirat` per level. No absolute path near `PATH_MAX` is named,
    /// and no process is spawned per level.
    pub(crate) fn deep(root: &std::path::Path, depth: usize) -> Vec<u8> {
        let name = b"deeplevel\0";
        let mut dir = open_root(root);
        for _ in 0..depth {
            // SAFETY: `dir` is live and `name` is NUL-terminated.
            let rc = unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr().cast(), 0o755) };
            if rc != 0 {
                let err = io::Error::last_os_error();
                assert_eq!(err.raw_os_error(), Some(libc::EEXIST), "mkdirat: {err}");
            }
            // SAFETY: `dir` is live and `name` is relative to it.
            let next = unsafe {
                libc::openat(
                    dir.as_raw_fd(),
                    name.as_ptr().cast(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
                )
            };
            assert!(next >= 0, "openat: {}", io::Error::last_os_error());
            // SAFETY: `next` is a fresh descriptor; dropping the old one closes it.
            dir = unsafe { OwnedFd::from_raw_fd(next) };
        }

        let leaf = b"leaf.txt\0";
        // SAFETY: `dir` is live and `leaf` is NUL-terminated.
        let fd = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                leaf.as_ptr().cast(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC | libc::O_CLOEXEC,
                0o644,
            )
        };
        assert!(fd >= 0, "openat leaf.txt: {}", io::Error::last_os_error());
        // SAFETY: `fd` was just returned by openat and is not owned elsewhere.
        let mut file = unsafe { File::from_raw_fd(fd) };
        file.write_all(b"hi").unwrap();
        drop(file);

        let mut path = root.as_os_str().as_bytes().to_vec();
        for _ in 0..depth {
            path.extend_from_slice(b"/deeplevel");
        }
        path
    }

    /// The names in the directory open at `dir`, without `.` and `..`.
    fn children(dir: &OwnedFd) -> Vec<CString> {
        // fdopendir owns the descriptor it is given, so hand it a duplicate.
        // SAFETY: `dir` is live and `dup` is a fresh descriptor.
        let dup = unsafe { libc::dup(dir.as_raw_fd()) };
        assert!(dup >= 0, "dup: {}", io::Error::last_os_error());
        // SAFETY: `dup` is a fresh descriptor, now owned by the DIR stream and
        // closed by `closedir` below.
        let stream = unsafe { libc::fdopendir(dup) };
        assert!(!stream.is_null(), "fdopendir: {}", io::Error::last_os_error());
        let mut names = Vec::new();
        loop {
            // SAFETY: `stream` is a live DIR for this loop.
            let entry = unsafe { libc::readdir(stream) };
            if entry.is_null() {
                break;
            }
            // SAFETY: readdir returns a NUL-terminated name inside `entry`.
            let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
            if name.to_bytes() != b"." && name.to_bytes() != b".." {
                names.push(name.to_owned());
            }
        }
        // SAFETY: `stream` came from fdopendir and is closed exactly once here.
        unsafe { libc::closedir(stream) };
        names
    }

    /// Empties the directory open at `dir` with `unlinkat`, one level at a
    /// time, so a tree deeper than `PATH_MAX` comes down without ever naming
    /// it. `std::fs::remove_dir_all` stalls on such a tree.
    fn remove_children(dir: &OwnedFd) {
        for name in children(dir) {
            // Directories open here; anything else opens only with ENOTDIR.
            // SAFETY: `dir` is live and `name` is NUL-terminated.
            let child = unsafe {
                libc::openat(
                    dir.as_raw_fd(),
                    name.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            let rc = if child >= 0 {
                // SAFETY: `child` is a fresh descriptor owned by this OwnedFd.
                let child = unsafe { OwnedFd::from_raw_fd(child) };
                remove_children(&child);
                drop(child);
                // SAFETY: `dir` is live and `name` names an empty directory.
                unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), libc::AT_REMOVEDIR) }
            } else {
                let err = io::Error::last_os_error();
                assert_eq!(
                    err.raw_os_error(),
                    Some(libc::ENOTDIR),
                    "openat {}: {err}",
                    name.to_string_lossy()
                );
                // SAFETY: `dir` is live and `name` names a non-directory.
                unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) }
            };
            assert_eq!(
                rc,
                0,
                "unlinkat {}: {}",
                name.to_string_lossy(),
                io::Error::last_os_error()
            );
        }
    }

    #[test]
    fn opens_a_leaf_deeper_than_path_max() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        // macOS PATH_MAX is 1024; Linux is 4096. Either way a path-based
        // `metadata` must fail while the relative openat helpers still work.
        let dir = deep(&root, 450);
        let leaf = [dir.clone(), b"/leaf.txt".to_vec()].concat();
        assert!(leaf.len() > 4096);

        let err = std::fs::metadata(std::ffi::OsStr::from_bytes(&leaf)).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ENAMETOOLONG), "metadata: {err}");

        let file = open_leaf_nofollow(&leaf).unwrap();
        let meta = file.metadata().unwrap();
        assert!(meta.is_file());
        assert_eq!(meta.len(), 2);
        assert!(open_dir(&dir).unwrap().as_raw_fd() >= 0);
        assert!(open_leaf_nofollow(&[dir, b"/missing".to_vec()].concat()).is_err());

        // Take the tree down by descriptor before TempDir drops: its
        // remove_dir_all on a >PATH_MAX tree is what used to stall.
        remove_children(&open_root(&root));
    }
}
