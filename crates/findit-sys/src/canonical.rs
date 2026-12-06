//! On-disk spelling of a path's last component (`engine/src/canonical.zig`).
//!
//! Uses `getattrlist(ATTR_CMN_NAME, FSOPT_NOFOLLOW)` on macOS so case-only
//! renames on case-insensitive APFS volumes are detected without opening a file descriptor.

use findit_core::score::path_basename;

#[cfg(target_os = "macos")]
mod imp {
    use std::ffi::{CString, c_char, c_int, c_uint, c_ushort, c_void};

    const ATTR_BIT_MAP_COUNT: c_ushort = 5;
    const ATTR_CMN_NAME: u32 = 0x0000_0001;
    const FSOPT_NOFOLLOW: c_uint = 0x0000_0001;

    #[repr(C)]
    struct AttrList {
        bitmapcount: c_ushort,
        reserved: u16,
        commonattr: u32,
        volattr: u32,
        dirattr: u32,
        fileattr: u32,
        forkattr: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct AttrReference {
        attr_dataoffset: i32,
        attr_length: u32,
    }

    #[repr(C)]
    struct OutBuf {
        len: u32,
        attr_ref: AttrReference,
        name: [u8; 1024],
    }

    // SAFETY: Standard Darwin libc syscall declared in <unistd.h> / <sys/attr.h>.
    unsafe extern "C" {
        fn getattrlist(
            path: *const c_char,
            attrlist: *mut c_void,
            attrbuf: *mut c_void,
            attrbufsize: usize,
            options: c_uint,
        ) -> c_int;
        fn getattrlistat(
            fd: c_int,
            path: *const c_char,
            attrlist: *mut c_void,
            attrbuf: *mut c_void,
            attrbufsize: usize,
            options: libc::c_ulong,
        ) -> c_int;
    }

    /// [`canonical_name`] of `name` inside the open directory `dir_fd`
    /// (`getattrlistat`), for paths at or over `PATH_MAX` (M2-108, rfrust M2).
    pub fn canonical_name_at<'a>(
        dir_fd: c_int,
        name: &[u8],
        buf: &'a mut [u8],
    ) -> Option<&'a [u8]> {
        if name.is_empty() || name.len() > 255 || name.contains(&b'/') {
            return None;
        }
        let c_name = CString::new(name).ok()?;
        name_query(buf, |al, out, size| {
            // SAFETY: `c_name` is NUL-terminated; `al`/`out` point at live
            // `#[repr(C)]` buffers of the stated sizes; `dir_fd` is borrowed.
            unsafe {
                getattrlistat(
                    dir_fd,
                    c_name.as_ptr(),
                    al,
                    out,
                    size,
                    libc::c_ulong::from(FSOPT_NOFOLLOW),
                )
            }
        })
    }

    pub fn canonical_name<'a>(path: &[u8], buf: &'a mut [u8]) -> Option<&'a [u8]> {
        if path.is_empty() || path.len() >= 1024 {
            return None;
        }
        let c_path = CString::new(path).ok()?;
        name_query(buf, |al, out, size| {
            // SAFETY: `c_path` is NUL-terminated; `al`/`out` point at live
            // `#[repr(C)]` buffers of the stated sizes.
            unsafe { getattrlist(c_path.as_ptr(), al, out, size, FSOPT_NOFOLLOW) }
        })
    }

    fn name_query(
        buf: &mut [u8],
        call: impl FnOnce(*mut c_void, *mut c_void, usize) -> c_int,
    ) -> Option<&[u8]> {
        let mut al = AttrList {
            bitmapcount: ATTR_BIT_MAP_COUNT,
            reserved: 0,
            commonattr: ATTR_CMN_NAME,
            volattr: 0,
            dirattr: 0,
            fileattr: 0,
            forkattr: 0,
        };
        let mut out = OutBuf {
            len: 0,
            attr_ref: AttrReference {
                attr_dataoffset: 0,
                attr_length: 0,
            },
            name: [0u8; 1024],
        };
        let out_size = std::mem::size_of::<OutBuf>();
        let rc = call(
            &mut al as *mut AttrList as *mut c_void,
            &mut out as *mut OutBuf as *mut c_void,
            out_size,
        );
        if rc != 0 {
            return None;
        }
        if (out.len as usize) > out_size || out.attr_ref.attr_length == 0 {
            return None;
        }
        let off = out.attr_ref.attr_dataoffset.max(0) as usize;
        let n = (out.attr_ref.attr_length - 1) as usize;
        // `attr_dataoffset` is relative to the start of `attr_ref` (offset 4 in `OutBuf`).
        let ref_offset_in_out = std::mem::offset_of!(OutBuf, attr_ref);
        let start = ref_offset_in_out + off;
        if start + n > out_size || n > buf.len() {
            return None;
        }
        // SAFETY: `start..start+n` is verified to lie within `out` (`out_size`).
        let raw_bytes =
            unsafe { std::slice::from_raw_parts(&out as *const OutBuf as *const u8, out_size) };
        buf[..n].copy_from_slice(&raw_bytes[start..start + n]);
        Some(&buf[..n])
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    use findit_core::score::path_basename;
    use std::os::unix::ffi::OsStrExt;

    pub fn canonical_name<'a>(path: &[u8], buf: &'a mut [u8]) -> Option<&'a [u8]> {
        if path.is_empty() {
            return None;
        }
        let os = std::ffi::OsStr::from_bytes(path);
        if std::fs::symlink_metadata(os).is_err() {
            return None;
        }
        let base = path_basename(path);
        if base.len() > buf.len() {
            return None;
        }
        buf[..base.len()].copy_from_slice(base);
        Some(&buf[..base.len()])
    }

    pub fn canonical_name_at<'a>(
        dir_fd: std::ffi::c_int,
        name: &[u8],
        buf: &'a mut [u8],
    ) -> Option<&'a [u8]> {
        let c_name = std::ffi::CString::new(name).ok()?;
        // SAFETY: an all-zero `stat` is valid; `c_name` is NUL-terminated.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `dir_fd` is borrowed for the call; `st` is writable.
        let rc =
            unsafe { libc::fstatat(dir_fd, c_name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) };
        if rc != 0 || name.len() > buf.len() {
            return None;
        }
        buf[..name.len()].copy_from_slice(name);
        Some(&buf[..name.len()])
    }
}

/// The canonical last component of `path`, written into `buf`, or `None` when
/// the path does not resolve. Symlinks are not followed.
pub fn canonical_name<'a>(path: &[u8], buf: &'a mut [u8]) -> Option<&'a [u8]> {
    imp::canonical_name(path, buf)
}

/// [`canonical_name`] of `name` inside the open directory `dir_fd`.
pub fn canonical_name_at<'a>(
    dir_fd: std::ffi::c_int,
    name: &[u8],
    buf: &'a mut [u8],
) -> Option<&'a [u8]> {
    imp::canonical_name_at(dir_fd, name, buf)
}

/// [`exists_exactly`] for `name` inside the open directory `dir_fd`; used for
/// paths too long for a path-based call.
pub fn exists_exactly_at(dir_fd: std::ffi::c_int, name: &[u8]) -> bool {
    let mut buf = [0u8; 1024];
    canonical_name_at(dir_fd, name, &mut buf).is_some_and(|got| got == name)
}

/// True when `path` resolves *and* its last component is spelled exactly as written.
pub fn exists_exactly(path: &[u8]) -> bool {
    let mut buf = [0u8; 1024];
    let want = path_basename(path);
    let Some(got) = canonical_name(path, &mut buf) else {
        return false;
    };
    want == got
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    #[cfg(target_os = "macos")]
    fn canonical_name_reports_the_on_disk_spelling() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("Report.MD"), b"x").unwrap();
        fs::create_dir_all(tmp.path().join("Sub Dir")).unwrap();
        let root = fs::canonicalize(tmp.path())
            .unwrap()
            .to_string_lossy()
            .into_owned();

        let mut buf = [0u8; 1024];
        let p = format!("{root}/Report.MD");
        assert_eq!(
            b"Report.MD",
            canonical_name(p.as_bytes(), &mut buf).unwrap()
        );
        assert!(exists_exactly(p.as_bytes()));

        let d = format!("{root}/Sub Dir");
        assert_eq!(b"Sub Dir", canonical_name(d.as_bytes(), &mut buf).unwrap());

        let gone = format!("{root}/nope.txt");
        assert!(canonical_name(gone.as_bytes(), &mut buf).is_none());
        assert!(!exists_exactly(gone.as_bytes()));

        let wrong = format!("{root}/report.md");
        assert!(!exists_exactly(wrong.as_bytes()));
        if let Some(got) = canonical_name(wrong.as_bytes(), &mut buf) {
            assert_eq!(b"Report.MD", got);
        }
    }

    #[test]
    fn exists_exactly_at_reports_the_on_disk_spelling_inside_a_directory_fd() {
        use std::os::fd::AsRawFd;
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("Report.MD"), b"x").unwrap();
        let dir = fs::File::open(tmp.path()).unwrap();
        let fd = dir.as_raw_fd();
        assert!(exists_exactly_at(fd, b"Report.MD"));
        assert!(!exists_exactly_at(fd, b"report.md"), "case differs");
        assert!(!exists_exactly_at(fd, b"nope.txt"));
        assert!(!exists_exactly_at(fd, b"a/b"), "a single component only");
        std::os::unix::fs::symlink("missing-target", tmp.path().join("link")).unwrap();
        assert!(
            exists_exactly_at(fd, b"link"),
            "a dangling symlink is not followed"
        );
    }
}

#[cfg(all(test, target_os = "linux"))]
mod linux_tests {
    use super::*;
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::panic::AssertUnwindSafe;

    #[test]
    fn non_utf8_path_does_not_panic_and_symlink_resolution_still_works() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("dir");
        std::fs::create_dir(&dir).unwrap();
        let target = dir.join("target.txt");
        std::fs::write(&target, b"x").unwrap();
        let link = dir.join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let resolved = std::fs::canonicalize(&link).unwrap();
        assert_eq!(resolved, std::fs::canonicalize(&target).unwrap());

        let odd = dir.join(OsStr::from_bytes(b"odd-\xff.txt"));
        if std::fs::write(&odd, b"y").is_err() {
            return;
        }
        let bytes = odd.as_os_str().as_bytes();
        let mut buf = [0u8; 64];
        let got = std::panic::catch_unwind(AssertUnwindSafe(|| {
            canonical_name(bytes, &mut buf).map(|name| name.to_vec())
        }))
        .expect("non-utf8 canonical_name panicked");
        assert_eq!(got.as_deref(), Some(b"odd-\xff.txt".as_slice()));
        assert!(exists_exactly(bytes));

        let via = dir.join("via");
        std::os::unix::fs::symlink(&odd, &via).unwrap();
        let resolved = std::fs::canonicalize(&via).unwrap();
        assert_eq!(resolved.as_os_str().as_bytes(), odd.as_os_str().as_bytes());
        let via_bytes = via.as_os_str().as_bytes();
        let via_name = std::panic::catch_unwind(AssertUnwindSafe(|| {
            canonical_name(via_bytes, &mut buf).map(|name| name.to_vec())
        }))
        .expect("symlink canonical_name panicked");
        assert_eq!(via_name.as_deref(), Some(b"via".as_slice()));
    }
}
