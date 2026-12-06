//! Read-only SQLite opens (L-01, rfrust H1).
//!
//! Every Findit database is in WAL mode. A plain `SQLITE_OPEN_READ_ONLY`
//! connection to a WAL database still creates (and writes) `<db>-shm` and
//! `<db>-wal` in the index directory, and fails outright when that directory
//! is read-only. There are two kinds of read-only consumer:
//!
//! * One-shot readers ([`Mode::Snapshot`]: the `findit` CLI, `snippets`, a
//!   read-only engine) must leave the index directory byte-for-byte unchanged
//!   and live for one command.
//!   - No `<db>-wal` beside the database means no writer connection is open
//!     and every committed page is in the main file (SQLite deletes the WAL
//!     when the last connection closes cleanly). The database is then opened
//!     with `mode=ro&immutable=1`: no locks, no shared memory, no sidecars, and
//!     it works on a read-only directory or volume.
//!   - A `<db>-wal` present means a writer is live (or crashed): committed rows
//!     may exist only in the WAL, so `immutable` would read stale pages. The
//!     connection is then a normal `SQLITE_OPEN_READ_ONLY` one that reads
//!     through the WAL; the sidecars already exist and are owned by the writer.
//! * Long-lived readers ([`Mode::Shared`]: the app's content/semantic readers
//!   of the helper's stores) must never use `immutable`: SQLite would read the
//!   main file without locks while another process appends and checkpoints,
//!   which yields stale and internally inconsistent pages (and spurious
//!   `SQLITE_CORRUPT`). They use a normal `SQLITE_OPEN_READ_ONLY` connection,
//!   which takes the WAL read locks and sees every commit; the `-wal`/`-shm`
//!   sidecars this may create are accepted. A writer that discards and
//!   recreates the file is detected with [`FileIdentity`] and the caller
//!   reopens.
//!
//! Every connection returned here also sets `PRAGMA query_only=1`.
use rusqlite::{Connection, OpenFlags};
use std::path::{Path, PathBuf};

/// How a read-only connection is opened (see the module docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// One-shot reader: no sidecars; `immutable` when no writer WAL exists.
    Snapshot,
    /// Long-lived reader beside a live writer process: never `immutable`.
    Shared,
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(suffix);
    PathBuf::from(s)
}

/// `file:` URI for `path` with SQLite's reserved characters escaped.
fn file_uri(path: &Path) -> String {
    let mut out = String::from("file:");
    for ch in path.to_string_lossy().chars() {
        match ch {
            '%' => out.push_str("%25"),
            '?' => out.push_str("%3f"),
            '#' => out.push_str("%23"),
            _ => out.push(ch),
        }
    }
    out.push_str("?mode=ro&immutable=1");
    out
}

/// Whether a writer's WAL is present beside `path`.
pub fn wal_present(path: &Path) -> bool {
    sidecar(path, "-wal").exists()
}

/// Opens `path` for a one-shot reader without creating sidecars
/// ([`Mode::Snapshot`]).
pub fn open(path: &Path) -> rusqlite::Result<Connection> {
    open_mode(path, Mode::Snapshot)
}

/// Opens `path` read-only in `mode`.
pub fn open_mode(path: &Path, mode: Mode) -> rusqlite::Result<Connection> {
    let base = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let immutable = mode == Mode::Snapshot && !wal_present(path) && path.to_str().is_some();
    let conn = if immutable {
        Connection::open_with_flags(file_uri(path), base | OpenFlags::SQLITE_OPEN_URI)?
    } else {
        Connection::open_with_flags(path, base)?
    };
    conn.pragma_update(None, "query_only", 1)?;
    Ok(conn)
}

/// The on-disk identity of a database file: `(st_dev, st_ino)`. A writer that
/// discards a damaged store and creates a new one changes it, while a reader
/// holding the old descriptor keeps reading the unlinked file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileIdentity {
    pub dev: u64,
    pub ino: u64,
}

impl FileIdentity {
    /// `None` when `path` does not exist (or cannot be stat'ed).
    pub fn of(path: &Path) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::metadata(path).ok()?;
        Some(Self {
            dev: meta.dev(),
            ino: meta.ino(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    fn make_wal_db(path: &Path, rows: i64) {
        let c = Connection::open(path).unwrap();
        c.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE t(x INTEGER);")
            .unwrap();
        for i in 0..rows {
            c.execute("INSERT INTO t VALUES (?1)", [i]).unwrap();
        }
    }

    #[test]
    fn closed_wal_database_opens_with_no_sidecars_even_in_a_read_only_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("odd ?#% dir");
        fs::create_dir(&dir).unwrap();
        let db = dir.join("x.sqlite");
        make_wal_db(&db, 3);
        assert_eq!(names(&dir), ["x.sqlite"]);
        let before = fs::read(&db).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
        let result = (|| {
            let c = open(&db)?;
            let n: i64 = c.query_row("SELECT count(*) FROM t", [], |r| r.get(0))?;
            let write = c.execute("INSERT INTO t VALUES (9)", []);
            Ok::<_, rusqlite::Error>((n, write.is_err()))
        })();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(result.unwrap(), (3, true));
        assert_eq!(names(&dir), ["x.sqlite"], "no -wal/-shm created");
        assert_eq!(fs::read(&db).unwrap(), before, "database unchanged");
    }

    #[test]
    fn live_writer_rows_still_in_the_wal_are_visible() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("x.sqlite");
        make_wal_db(&db, 1);
        let writer = Connection::open(&db).unwrap();
        writer
            .execute_batch("PRAGMA wal_autocheckpoint=0; INSERT INTO t VALUES (7);")
            .unwrap();
        assert!(wal_present(&db));
        let c = open(&db).unwrap();
        let n: i64 = c
            .query_row("SELECT count(*) FROM t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 2, "uncheckpointed WAL row must be read");
        drop(writer);
    }

    fn count(c: &Connection) -> rusqlite::Result<i64> {
        c.query_row("SELECT count(*) FROM t", [], |r| r.get(0))
    }

    /// rfrust H1: the reviewer's interleaving. A long-lived reader opened
    /// while no writer was connected (no `-wal`), then another connection
    /// grows the table, checkpoints and keeps rewriting it. An `immutable`
    /// reader saw a count that was neither the old nor the new size (25384
    /// for 40000 → 66666) and SQLITE_CORRUPT; a shared reader sees exactly
    /// each committed state and a consistent file.
    #[test]
    fn shared_reader_follows_a_writer_that_starts_after_it_opened() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("x.sqlite");
        {
            let c = Connection::open(&db).unwrap();
            c.execute_batch(
                "PRAGMA journal_mode=WAL; CREATE TABLE t(x INTEGER PRIMARY KEY, y BLOB);
                 WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<40000)
                 INSERT INTO t SELECT i, randomblob(64) FROM n;",
            )
            .unwrap();
        }
        assert!(
            !wal_present(&db),
            "no writer connected when the reader opens"
        );
        let reader = open_mode(&db, Mode::Shared).unwrap();
        assert_eq!(count(&reader).unwrap(), 40000);
        let writer = Connection::open(&db).unwrap();
        writer
            .execute_batch(
                "PRAGMA wal_autocheckpoint=0;
                 WITH RECURSIVE n(i) AS (SELECT 40001 UNION ALL SELECT i+1 FROM n WHERE i<66666)
                 INSERT INTO t SELECT i, randomblob(64) FROM n;",
            )
            .unwrap();
        assert_eq!(count(&reader).unwrap(), 66666, "commit in the WAL is seen");
        writer
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
        assert_eq!(count(&reader).unwrap(), 66666, "and after the checkpoint");
        // Churn: the writer rewrites and checkpoints while the reader counts.
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let churn = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                let mut round = 0;
                while !stop.load(std::sync::atomic::Ordering::Acquire) && round < 20 {
                    writer
                        .execute_batch(
                            "BEGIN; DELETE FROM t WHERE x > 40000;
                             WITH RECURSIVE n(i) AS (SELECT 40001 UNION ALL SELECT i+1 FROM n WHERE i<66666)
                             INSERT INTO t SELECT i, randomblob(64) FROM n; COMMIT;
                             PRAGMA wal_checkpoint(PASSIVE);",
                        )
                        .unwrap();
                    round += 1;
                }
                round
            })
        };
        let mut reads = 0;
        while !churn.is_finished() {
            let n = count(&reader).expect("no SQLITE_CORRUPT while the writer checkpoints");
            assert_eq!(n, 66666, "every committed state has 66666 rows");
            reads += 1;
        }
        stop.store(true, std::sync::atomic::Ordering::Release);
        assert!(churn.join().unwrap() > 0 && reads > 0);
        let ok: String = reader
            .query_row("PRAGMA quick_check(1)", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ok, "ok");
    }

    #[test]
    fn file_identity_changes_when_the_database_is_replaced() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("x.sqlite");
        make_wal_db(&db, 1);
        // Hold the original descriptor like a live reader: Linux filesystems
        // can immediately recycle an unlinked inode once no fd references it.
        let _held = std::fs::File::open(&db).unwrap();
        let before = FileIdentity::of(&db).unwrap();
        assert_eq!(FileIdentity::of(&db), Some(before));
        crate::health::discard(&db).unwrap();
        assert_eq!(FileIdentity::of(&db), None);
        make_wal_db(&db, 2);

        assert_ne!(FileIdentity::of(&db), Some(before));
    }
}
