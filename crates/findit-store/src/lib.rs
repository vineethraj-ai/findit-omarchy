#![forbid(unsafe_code)]

pub mod content;
pub mod frecency;
pub mod health;
pub mod ro;
pub mod semantic;
pub mod wyhash;

pub(crate) struct SqlText<'a>(pub(crate) &'a [u8]);

impl rusqlite::ToSql for SqlText<'_> {
    fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
        Ok(rusqlite::types::ToSqlOutput::Borrowed(
            rusqlite::types::ValueRef::Text(self.0),
        ))
    }
}

/// Best-effort idle maintenance: a reader may keep its WAL snapshot pinned.
/// Temporarily disable SQLite's busy wait, restoring the connection policy
/// even if checkpointing fails. Call only while owning the writer connection.
fn checkpoint_idle(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    if conn.is_readonly("main")? {
        return Ok(());
    }
    let timeout: i64 = conn.query_row("PRAGMA busy_timeout", [], |r| r.get(0))?;
    conn.pragma_update(None, "busy_timeout", 0)?;
    let result = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
        r.get::<_, i64>(0)
    });
    let restore = conn.pragma_update(None, "busy_timeout", timeout);
    restore?;
    match result {
        Ok(_) => Ok(()), // A nonzero busy column leaves the reader's WAL intact.
        Err(rusqlite::Error::SqliteFailure(e, _))
            if e.code == rusqlite::ErrorCode::DatabaseBusy =>
        {
            Ok(())
        }
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    /// Verifies that the bundled SQLite build in `rusqlite` matches the compile options
    /// required by `docs/RUST_REWRITE_PLAN.md` §2.1 & §5 (`ENABLE_FTS5`, `THREADSAFE=2`,
    /// `DQS=0`, `OMIT_LOAD_EXTENSION`, `OMIT_DEPRECATED`, `DEFAULT_WAL_SYNCHRONOUS=1`)
    /// and that the FTS5 `trigram` tokenizer and `contentless_delete=1` work.
    #[test]
    fn sqlite_compile_options_and_fts5_trigram_contentless_delete() {
        let conn = Connection::open_in_memory().unwrap();
        let mut stmt = conn.prepare("PRAGMA compile_options").unwrap();
        let opts: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();

        println!("SQLite PRAGMA compile_options: {opts:?}");
        for required in [
            "ENABLE_FTS5",
            "THREADSAFE=2",
            "DQS=0",
            "OMIT_LOAD_EXTENSION",
            "OMIT_DEPRECATED",
            "DEFAULT_WAL_SYNCHRONOUS=1",
        ] {
            assert!(
                opts.iter().any(|o| o == required),
                "missing SQLite compile option {required:?} in {opts:?}"
            );
        }
        let dqs_err = conn.execute_batch("SELECT \"not_a_column\";");
        assert!(
            dqs_err.is_err(),
            "expected SQLITE_DQS=0 to reject double-quoted string literals"
        );

        // Verify FTS5 trigram + contentless_delete=1
        conn.execute_batch(
            "CREATE VIRTUAL TABLE body USING fts5(path UNINDEXED, text, tokenize='trigram', content='', contentless_delete=1);
             INSERT INTO body(rowid, path, text) VALUES (1, '/a.txt', 'the quick brown fox');
             INSERT INTO body(rowid, path, text) VALUES (2, '/b.txt', 'jumps over the lazy dog');",
        )
        .unwrap();

        let count_before: i64 = conn
            .query_row(
                "SELECT count(*) FROM body WHERE body MATCH '\"quick\"'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(1, count_before);

        conn.execute("DELETE FROM body WHERE rowid = 1", [])
            .unwrap();

        let count_after: i64 = conn
            .query_row(
                "SELECT count(*) FROM body WHERE body MATCH '\"quick\"'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(0, count_after);
    }

    /// CP2 review S1: `PRAGMA compile_options` lists both `OMIT_LOAD_EXTENSION` and
    /// `ENABLE_LOAD_EXTENSION` in the bundled amalgamation; prove extension loading is
    /// actually unavailable (`load_extension` is not a function) at runtime.
    #[test]
    fn sqlite_extension_loading_is_unavailable() {
        let conn = Connection::open_in_memory().unwrap();
        let err = conn
            .query_row("SELECT load_extension('x')", [], |r| r.get::<_, i64>(0))
            .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("no such function") || msg.contains("not authorized"),
            "load_extension must be unavailable: {msg}"
        );
    }
}
