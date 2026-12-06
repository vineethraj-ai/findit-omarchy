//! M2-104: content coverage survives an interrupted run. A writer marks the
//! store partial before its walk, complete only after a full scan drains, and
//! the next run resumes (bodies already indexed with matching metadata are not
//! read again). Readers see the persisted state.
use findit_engine::{Engine, Options};
use findit_store::content::{Coverage, Store};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

fn tree(base: &Path, files: usize) -> PathBuf {
    let root = base.join("tree");
    for i in 0..files {
        let dir = root.join(format!("d{:02}", i / 100));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(format!("body{i:04}.txt")),
            format!("coverage quokka body {i}\n"),
        )
        .unwrap();
    }
    root
}

fn options(root: &Path, support: &Path, read_only: bool) -> Options {
    let mut options = Options::new(if read_only {
        Vec::new()
    } else {
        vec![root.as_os_str().as_encoded_bytes().to_vec()]
    });
    options.app_support_dir = Some(support.as_os_str().as_encoded_bytes().to_vec());
    options.persist = true;
    options.index_content = true;
    options.index_tags = false;
    options.read_only = read_only;
    options
}

fn writer(root: &Path, support: &Path) -> Arc<Engine> {
    Engine::create(options(root, support, false)).unwrap()
}

fn bodies_indexed(engine: &Engine) -> u64 {
    engine
        .shared
        .lock()
        .unwrap()
        .content
        .as_ref()
        .unwrap()
        .bodies_indexed
        .load(Ordering::Acquire)
}

#[test]
fn interrupted_content_run_is_partial_and_the_next_run_resumes() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let root = tree(&base, 600);
    let support = base.join("support");

    // A complete run ends `Complete`.
    let engine = writer(&root, &support);
    engine.wait_idle();
    assert_eq!(engine.content_coverage(), Some(Coverage::Complete));
    assert!(!engine.content_is_partial());
    assert_eq!(bodies_indexed(&engine), 600);
    engine.destroy();
    let generation = Store::open_read_only(&support)
        .unwrap()
        .coverage_generation();

    // Simulate a run killed after part of its bodies: a third are missing and
    // the store says partial (what an interrupted run leaves on disk).
    {
        let store = Store::open(Some(&support), true, 0).unwrap();
        let mut all = Vec::new();
        let mut after = 0;
        loop {
            let chunk = store.meta_paths_after(after).unwrap();
            if chunk.is_empty() {
                break;
            }
            after = chunk.last().unwrap().0;
            all.extend(chunk.into_iter().map(|(_, p)| p));
        }
        let forget: Vec<&[u8]> = all.iter().step_by(3).map(Vec::as_slice).collect();
        store.commit_batch(&forget, &[], None, |_| {}).unwrap();
        store.set_coverage(Coverage::Partial).unwrap();
    }

    // A reader reports it.
    let reader = Engine::create(options(&root, &support, true)).unwrap();
    assert_eq!(reader.content_coverage(), Some(Coverage::Partial));
    reader.destroy();

    // The next writer run re-reads only the missing bodies and ends complete.
    let engine = writer(&root, &support);
    engine.wait_idle();
    assert_eq!(bodies_indexed(&engine), 200, "resumed, not restarted");
    assert_eq!(engine.content_coverage(), Some(Coverage::Complete));
    engine.destroy();
    let store = Store::open_read_only(&support).unwrap();
    assert_eq!(store.coverage(), Some(Coverage::Complete));
    assert_eq!(store.file_count(), 600);
    assert!(store.coverage_generation() > generation);
}

#[test]
fn writer_marks_partial_before_its_walk_and_a_stopped_run_stays_partial() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let root = tree(&base, 50);
    let support = base.join("support");
    let engine = writer(&root, &support);
    engine.wait_idle();
    assert_eq!(engine.content_coverage(), Some(Coverage::Complete));
    engine.destroy();

    // New files, then a writer that stops before its content scan can finish:
    // the store it leaves behind is partial, never "complete" with the new
    // names unindexed.
    for i in 0..20 {
        std::fs::write(root.join(format!("late{i}.txt")), "late quokka\n").unwrap();
    }
    let engine = writer(&root, &support);
    assert_eq!(
        Store::open_read_only(&support).unwrap().coverage(),
        Some(Coverage::Partial),
        "marked partial at open, before the walk publishes names"
    );
    engine.destroy();
    let left = Store::open_read_only(&support).unwrap();
    if left.file_count() < 70 {
        assert_eq!(left.coverage(), Some(Coverage::Partial));
    }
    drop(left);
    let engine = writer(&root, &support);
    engine.wait_idle();
    assert_eq!(engine.content_coverage(), Some(Coverage::Complete));
    engine.destroy();
    assert_eq!(Store::open_read_only(&support).unwrap().file_count(), 70);
}

/// A 3.0 store can already have the old guard. The app opens its shared reader
/// before the helper starts. Healthy files must immediately satisfy the same
/// native body query that PlainBodyQuery generates for plain "quokka".
#[test]
fn upgrading_reader_serves_hits_and_writer_repairs_a_guarded_store_in_place() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let root = tree(&base, 300);
    let support = base.join("support");
    let engine = writer(&root, &support);
    engine.wait_idle();
    engine.destroy();
    {
        let store = Store::open(Some(&support), true, 0).unwrap();
        let c = store.conn.lock().unwrap();
        let mut sql = String::new();
        for round in 0..40i64 {
            sql.push_str("BEGIN;");
            for k in 0..30i64 {
                sql.push_str(&format!(
                    "INSERT INTO body(rowid, path, text) VALUES ({}, 'p', 'quokka orphan');",
                    1_000_000 + round * 30 + k
                ));
            }
            if round >= 5 {
                sql.push_str(&format!(
                    "INSERT INTO body(rowid, path, text) VALUES ({}, 'p', 'churn again');",
                    1_000_000 + (round - 5) * 30 + 3
                ));
            }
            sql.push_str("COMMIT;");
        }
        for round in 5..40i64 {
            sql.push_str(&format!(
                "DELETE FROM body WHERE rowid = {};",
                1_000_000 + (round - 5) * 30 + 3
            ));
        }
        sql.push_str("INSERT OR REPLACE INTO state VALUES('fts_rowid_guard','1');");
        c.execute_batch(&sql).unwrap();
    }
    let store = Store::open(Some(&support), true, 0).unwrap();
    assert!(store.orphan_postings().unwrap() > 0);
    let ranked = "SELECT meta.path FROM body JOIN meta ON meta.rowid=body.rowid WHERE body MATCH 'quokka' ORDER BY rank";
    assert!(
        store
            .conn
            .lock()
            .unwrap()
            .query_row(ranked, [], |r| r.get::<_, String>(0))
            .is_err()
    );
    drop(store);

    use std::os::unix::fs::MetadataExt;
    let db = support.join("index/content.sqlite");
    let inode = std::fs::metadata(&db).unwrap().ino();
    let mut opts = options(&root, &support, false);
    opts.external_content = true;
    let app = Engine::create(opts).unwrap();
    app.wait_idle();
    let query = br#"content:"quokka""#;
    use std::os::unix::fs::PermissionsExt;
    let index_dir = support.join("index");
    let permissions = index_dir.metadata().unwrap().permissions();
    std::fs::set_permissions(&index_dir, std::fs::Permissions::from_mode(0o500)).unwrap();
    let hits = app.query(query);
    std::fs::set_permissions(&index_dir, permissions).unwrap();
    assert!(!index_dir.join("content-repair.request").exists());
    assert_eq!(
        app.content_index_state(),
        "repairing",
        "failed signal is remembered"
    );
    assert!(!app.query(query).items.is_empty());
    assert_eq!(hits.filter_error, 0);
    assert!(!hits.items.is_empty(), "rows while the writer is stopped");
    assert_eq!(app.content_index_state(), "repairing");
    assert_eq!(app.status().content_health, 2);
    assert!(support.join("index/content-repair.request").is_file());

    let mut helper_options = options(&root, &support, true);
    helper_options.content_writer = true;
    helper_options.roots = vec![root.as_os_str().as_encoded_bytes().to_vec()];
    let helper = Engine::create(helper_options).unwrap();
    helper.wait_idle();
    assert_eq!(helper.content_rebuilds.load(Ordering::Acquire), 0);
    assert_eq!(bodies_indexed(&helper), 0, "no healthy file was reread");
    assert_eq!(helper.content_coverage(), Some(Coverage::Complete));
    assert_eq!(std::fs::metadata(&db).unwrap().ino(), inode);
    assert_eq!(app.content_index_state(), "ok");
    assert_eq!(app.status().content_health, 1);
    let repaired = app.query(query);
    assert_eq!(repaired.filter_error, 0);
    assert_eq!(repaired.items.len(), hits.items.len());
    // Now the helper has finished its startup audit. Wake it solely through
    // a real reader failure, and prove it rereads exactly the affected file.
    let store = Store::open(Some(&support), true, 0).unwrap();
    let affected = root.join("d00/body0000.txt");
    assert_eq!(
        store
            .conn
            .lock()
            .unwrap()
            .execute(
                "DELETE FROM body_docsize WHERE id=(SELECT rowid FROM meta WHERE path=?1)",
                [affected.to_str().unwrap()]
            )
            .unwrap(),
        1
    );
    let epoch = store.posting_repair_epoch();
    assert!(!app.query(query).items.is_empty());
    let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while std::time::Instant::now() < until {
        if store.posting_repair_epoch() > epoch && bodies_indexed(&helper) == 1 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(store.posting_repair_epoch() > epoch);
    assert_eq!(bodies_indexed(&helper), 1);
    assert_eq!(helper.content_rebuilds.load(Ordering::Acquire), 0);
    assert_eq!(app.status().content_health, 1);
    drop(store);
    helper.destroy();
    app.destroy();

    let store = Store::open(Some(&support), true, 0).unwrap();
    assert_eq!(store.orphan_postings().unwrap(), 0);
    assert_eq!(store.file_count(), 300);
    assert!(
        store
            .conn
            .lock()
            .unwrap()
            .query_row(ranked, [], |r| r.get::<_, String>(0))
            .is_ok()
    );
}

/// The second writer checks a versioned state row, not the posting lists.
/// Leave multiple segments so an unnecessary optimize would change them.
#[test]
fn later_writer_opens_skip_postings_and_preserve_unmerged_segments() {
    fn segment_rows(store: &Store) -> Vec<(i64, Vec<u8>)> {
        let conn = store.conn.lock().unwrap();
        conn.prepare("SELECT id, block FROM body_data ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let root = tree(&base, 10);
    let support = base.join("support");
    let engine = writer(&root, &support);
    engine.wait_idle();
    let content = engine.shared.lock().unwrap().content.clone().unwrap();
    assert_eq!(content.posting_audits.load(Ordering::Acquire), 1);
    assert!(content.store().posting_audit_current().unwrap());
    engine.destroy();
    drop(content);

    let store = Store::open(Some(&support), true, 0).unwrap();
    for file in 0..5 {
        let path = root.join(format!("d00/body{file:04}.txt"));
        let meta = std::fs::metadata(&path).unwrap();
        use std::os::unix::fs::MetadataExt;
        store
            .put_body(
                path.as_os_str().as_encoded_bytes(),
                meta.mtime() * 1_000_000_000 + meta.mtime_nsec(),
                meta.len(),
                0,
                &std::fs::read(&path).unwrap(),
                None,
            )
            .unwrap();
    }
    let segments: u32 = store
        .conn
        .lock()
        .unwrap()
        .query_row("SELECT count(DISTINCT segid) FROM body_idx", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert!(segments > 1);
    let before = segment_rows(&store);
    // Even a real request that finds no damage must not optimize again.
    assert_eq!(store.repair_orphan_postings(|| panic!("clean")).unwrap(), 0);
    assert_eq!(segment_rows(&store), before);
    drop(store);

    for _ in 0..2 {
        let engine = writer(&root, &support);
        engine.wait_idle();
        let content = engine.shared.lock().unwrap().content.clone().unwrap();
        assert_eq!(content.posting_audits.load(Ordering::Acquire), 0);
        assert_eq!(content.bodies_indexed.load(Ordering::Acquire), 0);
        assert_eq!(segment_rows(content.store()), before);
        assert_eq!(engine.status().content_health, 1);
        engine.destroy();
    }
}

#[test]
fn partial_on_launch_remembers_a_completed_legacy_scan_but_not_an_interrupted_first_scan() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(Some(dir.path()), true, 0).unwrap();
    store.set_coverage(Coverage::Partial).unwrap();
    store.set_coverage(Coverage::Partial).unwrap();
    assert!(!store.has_completed_scan());
    // The old writer persisted only the current status.
    store
        .conn
        .lock()
        .unwrap()
        .execute("UPDATE state SET value='complete' WHERE key='coverage'", [])
        .unwrap();
    store.set_coverage(Coverage::Partial).unwrap();
    drop(store);
    let reader = Store::open_read_only(dir.path()).unwrap();
    assert_eq!(reader.coverage(), Some(Coverage::Partial));
    assert!(reader.has_completed_scan());
}

#[test]
fn unreadable_audit_certificate_requests_structural_validation() {
    use std::io::{Seek, SeekFrom, Write};
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let root = tree(&base, 5);
    let support = base.join("support");
    let engine = writer(&root, &support);
    engine.wait_idle();
    engine.destroy();
    let store = Store::open(Some(&support), true, 0).unwrap();
    let page_start = {
        let conn = store.conn.lock().unwrap();
        let root_page = conn
            .query_row(
                "SELECT rootpage FROM sqlite_schema WHERE name='state'",
                [],
                |r| r.get::<_, u32>(0),
            )
            .unwrap();
        let page_size = conn
            .query_row("PRAGMA page_size", [], |r| r.get::<_, u32>(0))
            .unwrap();
        u64::from(root_page - 1) * u64::from(page_size)
    };
    drop(store);
    let db = support.join("index/content.sqlite");
    let mut file = std::fs::OpenOptions::new().write(true).open(&db).unwrap();
    file.seek(SeekFrom::Start(page_start)).unwrap();
    file.write_all(&[0xff]).unwrap();
    drop(file);
    let engine = writer(&root, &support);
    engine.wait_idle();
    assert_eq!(
        engine.content_rebuilds.load(Ordering::Acquire),
        1,
        "confirmed physical corruption"
    );
    assert!(!engine.query(b"content:quokka").items.is_empty());
    engine.destroy();
}
