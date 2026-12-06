//! Extended-attribute reads and writes (test fixtures, Linux `user.*` tags,
//! and the parity harness set Finder tags).

use std::ffi::CStr;
use std::io;

const XATTR_CAP: usize = 16 * 1024 * 1024;

/// `setxattr`. Returns the libc result (0 on success, -1 on error).
#[cfg(any(target_os = "macos", target_os = "ios"))]
pub fn set(path: &CStr, name: &CStr, value: &[u8]) -> i32 {
    // SAFETY: both strings are NUL-terminated and `value` is a readable slice of
    // `value.len()` bytes; Darwin `setxattr` copies it before returning.
    unsafe {
        libc::setxattr(
            path.as_ptr(),
            name.as_ptr(),
            value.as_ptr().cast::<std::ffi::c_void>(),
            value.len(),
            0,
            0,
        )
    }
}

/// Linux `setxattr` takes five arguments (no position).
#[cfg(target_os = "linux")]
pub fn set(path: &CStr, name: &CStr, value: &[u8]) -> i32 {
    // SAFETY: both strings are NUL-terminated and `value` is a readable slice of
    // `value.len()` bytes. Linux `setxattr` copies it before returning; flags 0
    // creates or replaces the attribute.
    unsafe {
        libc::setxattr(
            path.as_ptr(),
            name.as_ptr(),
            value.as_ptr().cast::<std::ffi::c_void>(),
            value.len(),
            0,
        )
    }
}

#[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "linux")))]
pub fn set(_path: &CStr, _name: &CStr, _value: &[u8]) -> i32 {
    -1
}

/// `removexattr`. Returns the libc result (0 on success, -1 on error).
#[cfg(any(target_os = "macos", target_os = "ios"))]
pub fn remove(path: &CStr, name: &CStr) -> i32 {
    // SAFETY: both strings are NUL-terminated and live for the call.
    unsafe { libc::removexattr(path.as_ptr(), name.as_ptr(), 0) }
}

#[cfg(target_os = "linux")]
pub fn remove(path: &CStr, name: &CStr) -> i32 {
    // SAFETY: both strings are NUL-terminated and live for the call.
    unsafe { libc::removexattr(path.as_ptr(), name.as_ptr()) }
}

#[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "linux")))]
pub fn remove(_path: &CStr, _name: &CStr) -> i32 {
    -1
}

/// Reads one extended attribute.
/// `Ok(empty)` for a missing attribute (`ENODATA` / `ENOATTR`) or a filesystem
/// that does not support xattrs (`EOPNOTSUPP`). `ERANGE` retries with a larger buffer.
#[cfg(target_os = "linux")]
pub fn get(path: &CStr, name: &CStr) -> io::Result<Vec<u8>> {
    read_attr(path, name, linux_get)
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
pub fn get(path: &CStr, name: &CStr) -> io::Result<Vec<u8>> {
    read_attr(path, name, apple_get)
}

#[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "linux")))]
pub fn get(_path: &CStr, _name: &CStr) -> io::Result<Vec<u8>> {
    Ok(Vec::new())
}

fn read_attr(
    path: &CStr,
    name: &CStr,
    call: impl Fn(&CStr, &CStr, *mut u8, usize) -> isize,
) -> io::Result<Vec<u8>> {
    let mut buf = vec![0u8; 256];
    loop {
        let n = call(path, name, buf.as_mut_ptr(), buf.len());
        if n >= 0 {
            buf.truncate(n as usize);
            return Ok(buf);
        }
        let err = io::Error::last_os_error();
        if is_absent(&err) {
            return Ok(Vec::new());
        }
        if err.raw_os_error() != Some(libc::ERANGE) {
            return Err(err);
        }
        let need = call(path, name, std::ptr::null_mut(), 0);
        let need = if need > 0 {
            need as usize
        } else {
            buf.len().saturating_mul(2).max(buf.len() + 1)
        };
        if need > XATTR_CAP || need <= buf.len() && buf.len() >= XATTR_CAP {
            return Err(err);
        }
        let next = need.max(buf.len().saturating_mul(2)).min(XATTR_CAP);
        if next <= buf.len() {
            return Err(err);
        }
        buf.resize(next, 0);
    }
}

fn is_absent(err: &io::Error) -> bool {
    match err.raw_os_error() {
        Some(libc::EOPNOTSUPP) => true,
        #[cfg(target_os = "linux")]
        Some(libc::ENODATA) => true,
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        Some(libc::ENOATTR) => true,
        _ => false,
    }
}

#[cfg(target_os = "linux")]
fn linux_get(path: &CStr, name: &CStr, buf: *mut u8, len: usize) -> isize {
    // SAFETY: path and name are NUL-terminated. A null buffer is only passed with
    // len 0, which asks for the attribute size. Otherwise `buf` points at `len` writable bytes.
    unsafe { libc::getxattr(path.as_ptr(), name.as_ptr(), buf.cast(), len) }
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
fn apple_get(path: &CStr, name: &CStr, buf: *mut u8, len: usize) -> isize {
    // SAFETY: path and name are NUL-terminated. A null buffer is only passed with
    // len 0, which asks for the attribute size. Otherwise `buf` points at `len` writable bytes.
    unsafe { libc::getxattr(path.as_ptr(), name.as_ptr(), buf.cast(), len, 0, 0) }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::ffi::CString;

    #[test]
    fn linux_xattr_round_trip_missing_and_oversized_buffer() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("attr.txt");
        std::fs::write(&file, b"x").unwrap();
        let path = CString::new(file.to_str().unwrap()).unwrap();
        let name = CString::new("user.xdg.tags").unwrap();
        let value = vec![b'a'; 4000];
        let rc = set(&path, &name, &value);
        if rc != 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EOPNOTSUPP) {
                return;
            }
            panic!("setxattr: {err}");
        }
        assert_eq!(get(&path, &name).unwrap(), value);
        let missing = CString::new("user.xdg.tags.missing").unwrap();
        assert!(get(&path, &missing).unwrap().is_empty());
        assert_eq!(remove(&path, &name), 0);
        assert!(get(&path, &name).unwrap().is_empty());
    }
}
