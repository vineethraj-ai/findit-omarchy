//! Borrowed Darwin directory entries without a per-name `CString` allocation.

use std::ffi::CStr;
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, BorrowedFd, IntoRawFd, RawFd};
use std::ptr::NonNull;

/// Owns one directory descriptor through its C directory stream.
/// Entry names borrow this stream until the next read; the reader is not Send/Sync.
pub struct DirectoryReader {
    stream: NonNull<libc::DIR>,
    fd: RawFd,
    failed: bool,
}

pub struct Entry<'a> {
    name: &'a CStr,
    kind: u8,
}

impl Entry<'_> {
    pub fn file_name(&self) -> &CStr {
        self.name
    }
    pub fn is_dir(&self) -> bool {
        self.kind == libc::DT_DIR
    }
    pub fn is_file(&self) -> bool {
        self.kind == libc::DT_REG
    }
    pub fn is_symlink(&self) -> bool {
        self.kind == libc::DT_LNK
    }
}

impl DirectoryReader {
    pub fn new(file: File) -> io::Result<Self> {
        let fd = file.into_raw_fd();
        // SAFETY: fd is a live descriptor whose ownership was transferred from File.
        // fdopendir takes ownership on success; on failure we must close it below.
        let stream = unsafe { libc::fdopendir(fd) };
        let Some(stream) = NonNull::new(stream) else {
            let err = io::Error::last_os_error();
            // SAFETY: failed fdopendir leaves this owned descriptor open.
            unsafe { libc::close(fd) };
            return Err(err);
        };
        Ok(Self {
            stream,
            fd,
            failed: false,
        })
    }

    pub fn next_entry(&mut self) -> io::Result<Option<Entry<'_>>> {
        if self.failed {
            return Ok(None);
        }
        // SAFETY: __error returns this thread's errno slot. The exclusively
        // borrowed stream is live; clearing errno distinguishes EOF from error.
        let raw = unsafe {
            *libc::__error() = 0;
            libc::readdir(self.stream.as_ptr())
        };
        if raw.is_null() {
            // SAFETY: no intervening C operation has changed this thread's errno.
            let errno = unsafe { *libc::__error() };
            if errno == 0 {
                return Ok(None);
            }
            self.failed = true;
            return Err(io::Error::from_raw_os_error(errno));
        }
        // SAFETY: readdir supplies a valid dirent with a NUL-terminated name.
        // Read only its initialized fields, not a reference to the full padded
        // struct. The returned view borrows &mut self, preventing another read
        // or closedir while the entry name can still be used.
        let (name, kind) = unsafe {
            (
                CStr::from_ptr(std::ptr::addr_of!((*raw).d_name).cast()),
                std::ptr::addr_of!((*raw).d_type).read(),
            )
        };
        Ok(Some(Entry { name, kind }))
    }
}

impl AsFd for DirectoryReader {
    fn as_fd(&self) -> BorrowedFd<'_> {
        // SAFETY: the stream owns fd until this reader drops. The borrow cannot
        // outlive the reader and never transfers descriptor ownership.
        unsafe { BorrowedFd::borrow_raw(self.fd) }
    }
}

impl Drop for DirectoryReader {
    fn drop(&mut self) {
        // SAFETY: exactly one fdopendir ownership reference; closes its fd once.
        unsafe { libc::closedir(self.stream.as_ptr()) };
    }
}
