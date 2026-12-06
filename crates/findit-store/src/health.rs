//! Structural health of an on-disk SQLite store (M2-104 lifecycle bug 2).
//!
//! A damaged `content.sqlite` used to answer every `content:` query with
//! nothing and no warning. [`check`] is the cheap open-time test (header,
//! size against the header's page count, schema readable); damage deeper in
//! the file surfaces as a query error, which [`is_corruption`] classifies.
//!
//! rfrust M1: while a writer has a `-wal`, the main file's length and its
//! header page count legitimately disagree (a checkpoint grows the file page
//! by page after it rewrites page 1), so the size test is skipped then; the
//! schema probe still reads through the WAL. A cheap verdict alone is never
//! grounds to discard a store that another process may have open; see
//! `Engine::open_content`.
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

const MAGIC: &[u8; 16] = b"SQLite format 3\0";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DbHealth {
    Missing,
    Healthy,
    /// A transient or access error cannot authorize removing a database.
    Unavailable,
    /// Damaged; the reason is for logs and status text.
    Corrupt(String),
}

/// Cheap structural check; reads the 100-byte header and the schema only.
/// The schema probe is a one-shot reader ([`crate::ro::Mode::Snapshot`]: no
/// sidecars); see [`check_mode`].
pub fn check(path: &Path) -> DbHealth {
    check_mode(path, crate::ro::Mode::Snapshot)
}

/// [`check`] with the schema probe opened in `mode`. A long-lived reader of
/// another process's store passes [`crate::ro::Mode::Shared`].
pub fn check_mode(path: &Path, mode: crate::ro::Mode) -> DbHealth {
    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return DbHealth::Missing,
        Err(_) => return DbHealth::Unavailable,
    };
    let len = meta.len();
    if len < 100 {
        return DbHealth::Corrupt(format!("truncated to {len} bytes"));
    }
    let mut header = [0u8; 100];
    if fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut header))
        .is_err()
    {
        return DbHealth::Unavailable;
    }
    if &header[..16] != MAGIC {
        return DbHealth::Corrupt("not a SQLite database (bad header)".into());
    }
    let page_size = match u16::from_be_bytes([header[16], header[17]]) {
        1 => 65_536u64,
        n if n >= 512 && n.is_power_of_two() => u64::from(n),
        n => return DbHealth::Corrupt(format!("bad page size {n}")),
    };
    // The in-header page count is valid when the version-valid-for number
    // equals the change counter (SQLite file format §1.3.7).
    let pages = u64::from(u32::from_be_bytes(header[28..32].try_into().unwrap()));
    let valid_for = header[92..96] == header[24..28];
    if valid_for && pages > 0 && len < pages * page_size && !crate::ro::wal_present(path) {
        return DbHealth::Corrupt(format!(
            "truncated: {len} bytes, header says {pages} pages of {page_size}"
        ));
    }
    let probe = crate::ro::open_mode(path, mode).and_then(|c| {
        c.query_row("SELECT count(*) FROM sqlite_master", [], |r| {
            r.get::<_, i64>(0)
        })
    });
    match probe {
        Ok(_) => DbHealth::Healthy,
        Err(e) if is_corruption(&e) => DbHealth::Corrupt(e.to_string()),
        Err(_) => DbHealth::Unavailable,
    }
}

/// [`check`] plus `PRAGMA quick_check(1)`, which reads every page. Writers
/// use it for migration, explicit offline validation, or suspected damage.
/// Both reads use a locking ([`crate::ro::Mode::Shared`]) connection, so a
/// concurrent checkpoint cannot make a healthy file look damaged.
pub fn deep_check(path: &Path) -> DbHealth {
    match check_mode(path, crate::ro::Mode::Shared) {
        DbHealth::Healthy => {}
        other => return other,
    }
    let verdict = crate::ro::open_mode(path, crate::ro::Mode::Shared)
        .and_then(|c| c.query_row("PRAGMA quick_check(1)", [], |r| r.get::<_, String>(0)));
    match verdict {
        Ok(v) if v == "ok" => DbHealth::Healthy,
        Ok(v) => DbHealth::Corrupt(v),
        Err(e) if is_corruption(&e) => DbHealth::Corrupt(e.to_string()),
        Err(_) => DbHealth::Unavailable,
    }
}

/// SQLite reported a damaged or foreign file.
pub fn is_corruption(err: &rusqlite::Error) -> bool {
    matches!(
        err.sqlite_error_code(),
        Some(rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase)
    )
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(suffix);
    PathBuf::from(s)
}

/// Removes a damaged database and its journal/WAL sidecars so a fresh one can
/// be created. Only for derived stores that can be rebuilt from the files
/// themselves: a stale WAL left beside a new database would be replayed into
/// it, so the sidecars go first.
pub fn discard(path: &Path) -> std::io::Result<()> {
    for suffix in ["-wal", "-shm", "-journal", ""] {
        let p = with_suffix(path, suffix);
        match fs::remove_file(&p) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db(dir: &Path) -> PathBuf {
        let p = dir.join("x.sqlite");
        let c = rusqlite::Connection::open(&p).unwrap();
        c.execute_batch(
            "PRAGMA journal_mode=WAL; CREATE TABLE t(x TEXT);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<400)
             INSERT INTO t SELECT hex(randomblob(200)) FROM n;",
        )
        .unwrap();
        drop(c);
        p
    }

    #[test]
    fn healthy_missing_and_each_damage_kind_are_told_apart() {
        let tmp = tempfile::tempdir().unwrap();
        let p = db(tmp.path());
        assert_eq!(check(&p), DbHealth::Healthy);
        assert_eq!(check(&tmp.path().join("nope.sqlite")), DbHealth::Missing);
        let good = fs::read(&p).unwrap();
        let damaged: [(&str, Vec<u8>); 3] = [
            ("zero-length", Vec::new()),
            ("truncate-half", good[..good.len() / 2].to_vec()),
            ("header-garbage", {
                let mut b = good.clone();
                b[..64].copy_from_slice(&[0xde; 64]);
                b
            }),
        ];
        for (how, bytes) in damaged {
            fs::write(&p, bytes).unwrap();
            assert!(matches!(check(&p), DbHealth::Corrupt(_)), "{how}");
        }
        assert!(
            fs::read_dir(tmp.path()).unwrap().count() == 1,
            "check creates no sidecars"
        );
        // Damage past the header and schema: only the deep check sees it.
        let mut tail = good.clone();
        let n = tail.len();
        for i in (n - 8192..n).step_by(97) {
            tail[i] ^= 0xff;
        }
        fs::write(&p, &tail).unwrap();
        assert_eq!(check(&p), DbHealth::Healthy);
        assert!(matches!(deep_check(&p), DbHealth::Corrupt(_)));
        fs::write(&p, &good).unwrap();
        assert_eq!(deep_check(&p), DbHealth::Healthy);
        discard(&p).unwrap();
        assert_eq!(check(&p), DbHealth::Missing);
    }

    /// rfrust M1 (reviewer: 40/40 rounds): a checker running while a live
    /// writer checkpoints a WAL that grew the database never reports it
    /// truncated or damaged.
    #[test]
    fn checkpoint_in_progress_is_not_reported_as_truncation() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("race.sqlite");
        let mut reasons = Vec::new();
        for _ in 0..8 {
            discard(&db).unwrap();
            let w = rusqlite::Connection::open(&db).unwrap();
            w.execute_batch(
                "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
                 CREATE TABLE t(x INTEGER PRIMARY KEY, y BLOB);
                 WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<20000)
                 INSERT INTO t SELECT i, randomblob(400) FROM n;",
            )
            .unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let checker = {
                let (stop, db) = (stop.clone(), db.clone());
                std::thread::spawn(move || {
                    let mut out = Vec::new();
                    let mut checks = 0u32;
                    while !stop.load(Ordering::Acquire) || checks == 0 {
                        if let DbHealth::Corrupt(r) = check(&db) {
                            out.push(r);
                        }
                        checks += 1;
                    }
                    out
                })
            };
            std::thread::sleep(std::time::Duration::from_millis(5));
            w.execute_batch("PRAGMA wal_checkpoint(FULL);").unwrap();
            stop.store(true, Ordering::Release);
            reasons.extend(checker.join().unwrap());
        }
        assert!(reasons.is_empty(), "false Corrupt verdicts: {reasons:?}");
    }
}
