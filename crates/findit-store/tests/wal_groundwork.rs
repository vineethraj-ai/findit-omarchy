use findit_store::{
    content::{PreparedBody, Store},
    frecency, semantic,
};
use rusqlite::Connection;

#[test]
fn writers_limit_retained_wal_size() {
    let dir = tempfile::tempdir().unwrap();
    let content = Store::open(Some(dir.path()), true, 0).unwrap();
    let semantic = semantic::Store::open(Some(dir.path()), true, 64).unwrap();
    let frecency = frecency::Store::open(Some(dir.path()), true).unwrap();
    let limit = |c: &Connection| {
        c.query_row::<i64, _, _>("PRAGMA journal_size_limit", [], |r| r.get(0))
            .unwrap()
    };
    assert_eq!(limit(&content.conn.lock().unwrap()), 67_108_864);
    assert_eq!(limit(&semantic.conn.lock().unwrap()), 67_108_864);
    assert_eq!(limit(&frecency.conn), 67_108_864);
}

#[test]
fn idle_truncates_200_mib_of_body_writes_and_tolerates_active_reader() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(Some(dir.path()), true, 0).unwrap();
    let path = dir.path().join("index/content.sqlite");
    let reader = Connection::open(&path).unwrap();
    reader
        .execute_batch("BEGIN; SELECT count(*) FROM meta;")
        .unwrap();
    let text = b"quartz needle body ".repeat(62_000);
    let mut written = 0;
    let mut id = 0;
    while written < 200 * 1024 * 1024 {
        id += 1;
        let name = format!("/fixture/body-{id}.txt");
        store
            .commit_batch(
                &[],
                &[PreparedBody {
                    path: name.as_bytes(),
                    mtime_ns: 1,
                    size: text.len() as u64,
                    file_id: id,
                    text: &text,
                    existed: false,
                    extracted: None,
                }],
                None,
                |_| {},
            )
            .unwrap();
        written += text.len();
    }
    let wal = path.with_file_name("content.sqlite-wal");
    let before = std::fs::metadata(&wal).unwrap().len();
    assert!(before > 1024 * 1024);
    let timeout_before: i64 = store
        .conn
        .lock()
        .unwrap()
        .query_row("PRAGMA busy_timeout", [], |r| r.get(0))
        .unwrap();
    store.checkpoint_idle().unwrap(); // busy is a normal result, not a failed write
    assert!(std::fs::metadata(&wal).unwrap().len() > 1024 * 1024);
    assert_eq!(
        reader
            .query_row::<i64, _, _>("SELECT count(*) FROM meta", [], |r| r.get(0))
            .unwrap(),
        0
    );
    reader.execute_batch("ROLLBACK;").unwrap();
    store.checkpoint_idle().unwrap();
    let after = std::fs::metadata(&wal).unwrap().len();
    println!("groundwork_wal bodies_bytes={written} wal_before={before} wal_after={after}");
    assert!(after < 1024 * 1024, "idle must truncate the retained WAL");
    assert_eq!(store.file_count(), id);
    let timeout_after: i64 = store
        .conn
        .lock()
        .unwrap()
        .query_row("PRAGMA busy_timeout", [], |r| r.get(0))
        .unwrap();
    assert_eq!(timeout_before, timeout_after);
    let read_only = Store::open_read_only(dir.path()).unwrap();
    read_only.checkpoint_idle().unwrap();
    assert_eq!(read_only.file_count(), id);
}
