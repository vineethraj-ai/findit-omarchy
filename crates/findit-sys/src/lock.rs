//! Process-wide persisted-index writer exclusion.
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;

pub fn try_exclusive(file: &File) -> io::Result<bool> {
    // SAFETY: the borrowed File keeps its valid descriptor alive for flock;
    // flock retains no Rust pointers and the lock is released when File closes.
    let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if result == 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    if error.kind() == io::ErrorKind::WouldBlock {
        Ok(false)
    } else {
        Err(error)
    }
}

/// Whether process `pid` exists (`kill(pid, 0)`): `EPERM` means it exists but
/// belongs to another user. A pid that does not fit `pid_t` is reported dead.
pub fn process_alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if pid <= 0 {
        return false;
    }
    // SAFETY: signal 0 performs only the existence and permission checks.
    if unsafe { libc::kill(pid, 0) } == 0 {
        return true;
    }
    io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// SQLite's unix VFS lock bytes (`os_unix.c`): PENDING, RESERVED and the
/// 510-byte SHARED range of the database file, and the WAL-index lock bytes
/// plus the dead-man switch of `<db>-shm` (every WAL connection holds a read
/// lock on it for as long as it is open).
const SQLITE_PENDING_BYTE: i64 = 0x4000_0000;
const SQLITE_DB_LOCK_LEN: i64 = 2 + 510;
const SQLITE_SHM_LOCK_START: i64 = 120;
const SQLITE_SHM_LOCK_LEN: i64 = 9;

/// Whether another process holds a lock on `path`'s byte range (`F_GETLK`:
/// nothing is acquired). Locks held by this process are never reported.
fn range_locked(path: &std::path::Path, start: i64, len: i64) -> io::Result<bool> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    // SAFETY: an all-zero `flock` is a valid value of this plain C struct.
    let mut probe: libc::flock = unsafe { std::mem::zeroed() };
    probe.l_type = libc::F_WRLCK as _;
    probe.l_whence = libc::SEEK_SET as _;
    probe.l_start = start as _;
    probe.l_len = len as _;
    // SAFETY: `file` keeps its descriptor valid for the call and `probe` is a
    // live, writable `flock` that F_GETLK fills in; no pointer is retained.
    let rc = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETLK, &mut probe) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    // `F_UNLCK` is a c_short on Apple targets and a c_int on Linux.
    let unlocked: libc::c_short = libc::F_UNLCK as _;
    Ok(probe.l_type != unlocked)
}

/// rfrust M1: whether any *other process* has SQLite database `path` open
/// through a locking connection (a WAL connection keeps a shared lock on the
/// database and on its `-shm` for its whole life; a rollback-journal one
/// while it reads or writes). Immutable (`immutable=1`) readers take no
/// locks and are not seen. Only `F_GETLK` is used, but closing the probe
/// descriptor drops this process's POSIX locks on the file, so call it only
/// while this process has no SQLite connection to `path`.
pub fn sqlite_open_elsewhere(path: &std::path::Path) -> io::Result<bool> {
    if range_locked(path, SQLITE_PENDING_BYTE, SQLITE_DB_LOCK_LEN)? {
        return Ok(true);
    }
    let mut shm = path.as_os_str().to_os_string();
    shm.push("-shm");
    range_locked(
        std::path::Path::new(&shm),
        SQLITE_SHM_LOCK_START,
        SQLITE_SHM_LOCK_LEN,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, Write};
    use std::process::{Command, Stdio};

    /// A separate `sqlite3` process holding a WAL connection is seen, and
    /// the probe sees nothing once it exits.
    #[test]
    fn another_process_holding_a_wal_connection_is_seen() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("x.sqlite");
        let status = Command::new("/usr/bin/sqlite3")
            .arg(&db)
            .arg("PRAGMA journal_mode=WAL; CREATE TABLE t(x); INSERT INTO t VALUES (1);")
            .stdout(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success());
        assert!(!sqlite_open_elsewhere(&db).unwrap(), "closed: nobody");
        let mut child = Command::new("/usr/bin/sqlite3")
            .arg(&db)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        writeln!(stdin, "SELECT count(*) FROM t;").unwrap();
        let mut line = String::new();
        std::io::BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert_eq!(line.trim(), "1");
        let seen = sqlite_open_elsewhere(&db).unwrap();
        drop(stdin);
        child.wait().unwrap();
        assert!(seen, "an idle WAL connection in another process is seen");
        assert!(!sqlite_open_elsewhere(&db).unwrap(), "after it exits");
        assert!(!sqlite_open_elsewhere(&tmp.path().join("missing")).unwrap());
    }
}
