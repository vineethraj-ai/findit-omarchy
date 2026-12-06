//! Semantic hit resolution preserves output and visits hash candidates, not the whole index.
use findit_core::{
    delta::{Delta, NewRecord},
    index::{Index, Kind, path_hash},
};
use findit_engine::{Engine, Options, engine::Shared};
use findit_store::semantic;
use std::sync::Arc;
#[cfg(debug_assertions)]
use std::sync::atomic::Ordering;
use std::time::Instant;

struct Running(Arc<Engine>);
impl Drop for Running {
    fn drop(&mut self) {
        self.0.destroy();
        semantic::set_embedder(None);
    }
}
struct Doc {
    id: u32,
    path: Vec<u8>,
    name: Vec<u8>,
}
fn insert(index: &mut Index, delta: &mut Delta, parent: &[u8], name: &[u8], kind: Kind) -> u32 {
    delta
        .insert(
            index,
            NewRecord {
                parent_path: parent,
                name,
                kind,
                flags: 0,
                size: 1,
                mtime_ns: 0,
                inode: 0,
                volume_id: 0,
            },
        )
        .unwrap()
}
fn path(parent: &[u8], name: &[u8]) -> Vec<u8> {
    [parent, b"/", name].concat()
}

fn check(engine: &Engine, label: &str, docs: &[&Doc]) -> u64 {
    #[cfg(debug_assertions)]
    let before = engine
        .shared
        .lock()
        .unwrap()
        .semantic_resolution_visits
        .load(Ordering::Relaxed);
    let start = Instant::now();
    let result = engine.query(b"sem:quartz");
    let elapsed = start.elapsed().as_nanos();
    #[cfg(debug_assertions)]
    let visits = engine
        .shared
        .lock()
        .unwrap()
        .semantic_resolution_visits
        .load(Ordering::Relaxed)
        - before;
    #[cfg(not(debug_assertions))]
    let visits = 0;
    let mut expected = docs.to_vec();
    expected.sort_unstable_by_key(|d| path_hash(&d.path));
    assert_eq!(result.items.len(), expected.len());
    assert_eq!(result.candidates, expected.len());
    assert_eq!(result.scored, expected.len());
    assert_eq!(result.filter_error, 0);
    assert_eq!(result.atom_count, 0);
    assert!(result.spans.is_empty());
    for (i, doc) in expected.iter().enumerate() {
        let hit = &result.items[i];
        assert_eq!(hit.file_id, doc.id);
        assert_eq!(hit.score, (1000 - i * 4) as u16);
        assert_eq!(hit.flags, 0);
        assert_eq!(hit.file_flags, 0);
        assert_eq!(hit.kind, Kind::File as u32);
        assert_eq!(hit.size, 1);
        assert_eq!(hit.mtime_ns, 0);
        assert_eq!(hit.repo_id, 0);
        assert_eq!(hit.match_mask, 0);
        assert_eq!(hit.spans_len, 0);
        assert_eq!(result.path(i), doc.path);
        assert_eq!(result.basename(i), doc.name);
    }
    println!(
        "semantic_resolution scenario={label} visits={visits} elapsed_ns={elapsed} hits={} instrumented={}",
        result.items.len(),
        cfg!(debug_assertions)
    );
    visits
}

#[test]
fn semantic_hash_resolution_preserves_live_deleted_and_renamed_hits_without_full_scan() {
    semantic::set_embedder(Some(semantic::hashed_embedder(64)));
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let root_dir = base.join("fixture");
    std::fs::create_dir(&root_dir).unwrap();
    let root = root_dir.as_os_str().as_encoded_bytes().to_vec();
    let engine = Running(Engine::create(Options::new(vec![root.clone()])).unwrap());
    engine.0.wait_idle();
    engine.0.watcher.stop();
    let alpha = path(&root, b"alpha");
    let bravo = path(&root, b"bravo");
    let (first, second, third) = {
        let mut shared = engine.0.shared.lock().unwrap();
        let Shared { index, delta, .. } = &mut *shared;
        let root_id = index.lookup_path(&root).unwrap();
        for i in 0..20_000 {
            index.add_record(
                root_id,
                format!("filler-{i}").as_bytes(),
                Kind::File,
                0,
                1,
                1,
            );
        }
        insert(index, delta, &root, b"alpha", Kind::Dir);
        let first = Doc {
            id: insert(index, delta, &root, b"first.txt", Kind::File),
            path: path(&root, b"first.txt"),
            name: b"first.txt".to_vec(),
        };
        let third = Doc {
            id: insert(index, delta, &alpha, b"third.txt", Kind::File),
            path: path(&alpha, b"third.txt"),
            name: b"third.txt".to_vec(),
        };
        index.freeze();
        let second = Doc {
            id: insert(index, delta, &root, b"second.txt", Kind::File),
            path: path(&root, b"second.txt"),
            name: b"second.txt".to_vec(),
        };
        (first, second, third)
    };
    let store = Arc::new(semantic::Store::open(Some(&base.join("support")), false, 64).unwrap());
    for doc in [&first, &second, &third] {
        store.note_body(path_hash(&doc.path), doc.id, b"quartz");
    }
    assert_eq!(store.vector_count(), 3);
    engine.0.shared.lock().unwrap().semantic = Some(store);
    let mut visits = vec![check(&engine.0, "all_resolve", &[&first, &second, &third])];
    {
        let mut shared = engine.0.shared.lock().unwrap();
        let Shared { index, delta, .. } = &mut *shared;
        assert!(delta.remove(index, &second.path));
    }
    visits.push(check(&engine.0, "deleted", &[&first, &third]));
    {
        let mut shared = engine.0.shared.lock().unwrap();
        let Shared { index, delta, .. } = &mut *shared;
        assert!(delta.rename(index, &alpha, &bravo));
        assert!(
            index.get(third.id).is_some(),
            "a live stale frozen hash must be rejected too"
        );
    }
    visits.push(check(&engine.0, "ancestor_renamed", &[&first]));
    {
        let mut shared = engine.0.shared.lock().unwrap();
        let Shared { index, delta, .. } = &mut *shared;
        assert!(delta.rename(index, &first.path, &path(&root, b"renamed.txt")));
    }
    visits.push(check(&engine.0, "leaf_renamed", &[]));
    // Three stored hit hashes across at most three index layers. Stale hits
    // must not turn this bounded resolution work into a 20k-record scan.
    #[cfg(debug_assertions)]
    assert!(
        visits.iter().all(|&n| n <= 9),
        "resolution visits: {visits:?}"
    );
}
