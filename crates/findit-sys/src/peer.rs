//! M2-090: local-socket peer credentials and readiness polling for the live
//! shared-index service. Only syscalls live here; the protocol is safe Rust in
//! `findit-engine::live_service`.
use std::io;
use std::os::fd::RawFd;

/// The effective user ID of this process.
pub fn effective_uid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// The effective user ID of the process at the other end of a connected
/// `AF_UNIX` stream socket (`getpeereid` on macOS/BSD, `SO_PEERCRED` on Linux).
pub fn peer_uid(fd: RawFd) -> io::Result<u32> {
    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
    {
        let mut uid: libc::uid_t = 0;
        let mut gid: libc::gid_t = 0;
        // SAFETY: fd is a caller-owned descriptor; uid/gid are valid out-pointers.
        if unsafe { libc::getpeereid(fd, &mut uid, &mut gid) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(uid)
    }
    #[cfg(target_os = "linux")]
    {
        // SAFETY: ucred is plain old data; zero is a valid initial value.
        let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: cred/len describe a writable buffer of the declared size.
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut cred as *mut libc::ucred).cast(),
                &mut len,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(cred.uid)
    }
    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "linux"
    )))]
    {
        let _ = fd;
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

/// Waits until any descriptor is readable (or hung up). Returns one flag per
/// descriptor; all false on timeout. `timeout_ms < 0` waits indefinitely.
pub fn poll_readable(fds: &[RawFd], timeout_ms: i32) -> io::Result<Vec<bool>> {
    let mut polls: Vec<libc::pollfd> = fds
        .iter()
        .map(|&fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    loop {
        // SAFETY: polls is a valid, exclusively borrowed array of pollfd.
        let rc = unsafe { libc::poll(polls.as_mut_ptr(), polls.len() as libc::nfds_t, timeout_ms) };
        if rc >= 0 {
            break;
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    Ok(polls
        .iter()
        .map(|p| p.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;

    #[test]
    fn peer_uid_of_a_socketpair_is_this_user() {
        let (a, b) = UnixStream::pair().unwrap();
        assert_eq!(peer_uid(a.as_raw_fd()).unwrap(), effective_uid());
        assert_eq!(peer_uid(b.as_raw_fd()).unwrap(), effective_uid());
    }

    #[test]
    fn poll_reports_readable_and_timeout() {
        let (mut a, b) = UnixStream::pair().unwrap();
        assert_eq!(poll_readable(&[b.as_raw_fd()], 10).unwrap(), vec![false]);
        a.write_all(b"x").unwrap();
        assert_eq!(poll_readable(&[b.as_raw_fd()], 1000).unwrap(), vec![true]);
    }
}
