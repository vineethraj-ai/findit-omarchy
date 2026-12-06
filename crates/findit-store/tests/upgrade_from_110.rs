//! [M2-116] `content.sqlite` written by Findit 1.1.0 (release commit 72d5597)
//! opened by 2.0, and the reverse. 1.1.0's schema had `meta` and the FTS5
//! `body` table at `user_version = 1`; 2.0 adds the `extracted` table without
//! bumping `user_version`. The SQL below is copied from 1.1.0's
//! `Store::init_schema` and `commit_batch`.

use std::path::Path;

use findit_core::index::{Index, Kind};
use findit_store::content::{DB_VERSION, FILTERS_ONLY_LIMIT, KnownMeta, Store as ContentStore};
use rusqlite::{Connection, params};

/// 1.1.0 `init_schema`, verbatim.
const SCHEMA_110: &str = "PRAGMA journal_mode=WAL;
     PRAGMA journal_size_limit=67108864;
     PRAGMA synchronous=NORMAL;
     PRAGMA temp_store=MEMORY;
     PRAGMA cache_size=-4000;";
const TABLES_110: &str = "CREATE TABLE IF NOT EXISTS meta (\n  path TEXT PRIMARY KEY,\n  mtime_ns INTEGER NOT NULL,\n  size INTEGER NOT NULL,\n  indexed_ms INTEGER NOT NULL\n);\nCREATE VIRTUAL TABLE IF NOT EXISTS body USING fts5(path UNINDEXED, text, tokenize='trigram', content='', contentless_delete=1);";
/// 1.1.0's search statement (`match_ids`).
const SEARCH_110: &str = "SELECT meta.path FROM body JOIN meta ON meta.rowid = body.rowid WHERE body MATCH ?1 ORDER BY rank LIMIT ?2";

/// Opens the database the way 1.1.0 did: same pragmas, drop-on-version-mismatch, same tables.
fn open_as_110(dir: &Path) -> Connection {
    let conn = Connection::open(dir.join("index").join("content.sqlite")).unwrap();
    conn.execute_batch(SCHEMA_110).unwrap();
    let ver: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    if ver != 1 {
        conn.execute_batch(
            "DROP TABLE IF EXISTS body; DROP TABLE IF EXISTS meta; PRAGMA user_version=1;",
        )
        .unwrap();
    }
    conn.execute_batch(TABLES_110).unwrap();
    conn
}

/// 1.1.0 `commit_batch` for one body.
fn put_110(conn: &Connection, path: &str, mtime_ns: i64, size: i64, text: &str) {
    let rowid: i64 = conn
        .query_row(
            "INSERT INTO meta(path, mtime_ns, size, indexed_ms) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(path) DO UPDATE SET mtime_ns = excluded.mtime_ns, size = excluded.size, indexed_ms = excluded.indexed_ms
             RETURNING rowid",
            params![path, mtime_ns, size, 1_763_000_000_000i64],
            |r| r.get(0),
        )
        .unwrap();
    conn.execute(
        "INSERT INTO body(rowid, path, text) VALUES (?1, ?2, ?3)",
        params![rowid, path, text],
    )
    .unwrap();
}

fn tables(conn: &Connection) -> Vec<String> {
    let mut stmt = conn
        .prepare("SELECT name FROM sqlite_master WHERE type='table' AND name IN ('meta','body','extracted') ORDER BY name")
        .unwrap();
    stmt.query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// A 1.1.0 content index: two bodies, no `extracted` table.
fn fixture_110(dir: &Path) {
    std::fs::create_dir_all(dir.join("index")).unwrap();
    let conn = open_as_110(dir);
    conn.execute_batch("PRAGMA user_version=1;").unwrap();
    put_110(
        &conn,
        "/u/notes/lease.txt",
        10,
        42,
        "the lease renewal is due in march",
    );
    put_110(
        &conn,
        "/u/notes/budget.md",
        11,
        30,
        "quarterly budget and lease costs",
    );
    assert_eq!(tables(&conn), ["body", "meta"]);
}

fn index() -> (Index, u32, u32) {
    let mut idx = Index::new();
    let u = idx.add_record(0, b"/u", Kind::Dir, 0, 0, 0);
    let notes = idx.add_record(u, b"notes", Kind::Dir, 0, 0, 0);
    let lease = idx.add_record(notes, b"lease.txt", Kind::File, 0, 42, 10);
    let budget = idx.add_record(notes, b"budget.md", Kind::File, 0, 30, 11);
    (idx, lease, budget)
}

#[test]
fn content_index_from_110_is_kept_and_gains_the_extracted_table() {
    assert_eq!(
        DB_VERSION, 1,
        "2.0 must keep user_version 1 or 1.1.0 drops the bodies on rollback"
    );
    let temp = tempfile::tempdir().unwrap();
    fixture_110(temp.path());

    let store = ContentStore::open(Some(temp.path()), true, 0).unwrap();
    assert!(!store.in_memory);
    assert_eq!(
        store.file_count(),
        2,
        "1.1.0 bodies are kept, not reindexed"
    );
    let (idx, lease, budget) = index();
    let mut hits = store
        .match_ids(&idx, &[b"lease"], true, FILTERS_ONLY_LIMIT, |_| true)
        .unwrap();
    hits.sort_unstable();
    let mut want = vec![lease, budget];
    want.sort_unstable();
    assert_eq!(hits, want);
    // No stored extraction yet: a document passage is never invented from a 1.1.0 body.
    let none = store
        .extracted_text(
            b"/u/notes/lease.txt",
            KnownMeta {
                mtime_ns: 10,
                size: 42,
            },
        )
        .unwrap();
    assert!(none.is_none());
    drop(store);

    let conn = Connection::open(temp.path().join("index").join("content.sqlite")).unwrap();
    assert_eq!(tables(&conn), ["body", "extracted", "meta"]);
    let ver: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(ver, 1);
}

#[test]
fn read_only_reader_handles_a_110_database_without_the_new_table() {
    // The CLI/helper read path opens the app's database without creating tables.
    let temp = tempfile::tempdir().unwrap();
    fixture_110(temp.path());
    let store = ContentStore::open_read_only(temp.path()).unwrap();
    assert_eq!(store.file_count(), 2);
    let (idx, lease, _) = index();
    let hits = store
        .match_ids(&idx, &[b"renewal"], true, FILTERS_ONLY_LIMIT, |_| true)
        .unwrap();
    assert_eq!(hits, vec![lease]);
    assert!(
        store
            .extracted_text(
                b"/u/notes/lease.txt",
                KnownMeta {
                    mtime_ns: 10,
                    size: 42
                }
            )
            .unwrap()
            .is_none()
    );
    let conn = Connection::open(temp.path().join("index").join("content.sqlite")).unwrap();
    assert_eq!(
        tables(&conn),
        ["body", "meta"],
        "a reader never alters the schema"
    );
}

#[test]
fn rollback_110_opens_a_20_database_without_dropping_bodies() {
    let temp = tempfile::tempdir().unwrap();
    fixture_110(temp.path());
    // 2.0 opens it (adds `extracted`) and stores one extracted document.
    drop(ContentStore::open(Some(temp.path()), true, 0).unwrap());
    let conn = Connection::open(temp.path().join("index").join("content.sqlite")).unwrap();
    conn.execute(
        "INSERT INTO extracted(path, mtime_ns, size, anchors, text) VALUES ('/u/notes/report.docx', 12, 900, '{}', x'00')",
        [],
    )
    .unwrap();
    drop(conn);

    // 1.1.0 opens the same file: same user_version, so nothing is dropped,
    // and its own query still answers. The extra table is simply ignored.
    let old = open_as_110(temp.path());
    let mut stmt = old.prepare(SEARCH_110).unwrap();
    let paths: Vec<String> = stmt
        .query_map(params!["\"budget\"", -1i64], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(paths, ["/u/notes/budget.md"]);
    let meta: i64 = old
        .query_row("SELECT count(*) FROM meta", [], |r| r.get(0))
        .unwrap();
    assert_eq!(meta, 2);
    let extracted: i64 = old
        .query_row("SELECT count(*) FROM extracted", [], |r| r.get(0))
        .unwrap();
    assert_eq!(extracted, 1, "1.1.0 leaves 2.0's table alone");
}

#[test]
fn a_newer_content_schema_is_treated_as_a_rebuildable_cache() {
    // Documented behaviour (docs/UPGRADE_2.0.md): a content index from a newer
    // Findit (user_version 2+) is dropped and rebuilt from the files on disk.
    // It is derived data; the name snapshot and the user's files are untouched.
    let temp = tempfile::tempdir().unwrap();
    fixture_110(temp.path());
    let conn = Connection::open(temp.path().join("index").join("content.sqlite")).unwrap();
    conn.execute_batch("PRAGMA user_version=2;").unwrap();
    drop(conn);
    let store = ContentStore::open(Some(temp.path()), true, 0).unwrap();
    assert_eq!(store.file_count(), 0);
    drop(store);
    let conn = Connection::open(temp.path().join("index").join("content.sqlite")).unwrap();
    let ver: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(ver, 1);
}
