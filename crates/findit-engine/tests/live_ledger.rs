//! Exact internal-injection assertions from deferred ledger §2. The ABI live
//! counterparts are in findit-parity/tests/abi_live_ledger.rs. No stub watcher.

#![cfg(target_os = "macos")]
#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::fs;
use std::ops::Deref;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use findit_core::delta::{FsEvent, FsEventOp};
use findit_core::history::{History, Kind};
use findit_engine::{Engine, Options};
use findit_sys::fsevents::{BuildOptions, Observation, Raw, build_batch, events, flag};

// FORCE_NON_BOOT is process-global. Keep all engines in this binary isolated.
static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

struct Running(Arc<Engine>);
impl Running {
    fn new(options: Options) -> Self {
        let e = Engine::create(options).unwrap();
        e.wait_idle();
        Self(e)
    }
}
impl Deref for Running {
    type Target = Engine;
    fn deref(&self) -> &Engine {
        &self.0
    }
}
impl Drop for Running {
    fn drop(&mut self) {
        self.0.destroy();
    }
}

struct Fixture {
    _tmp: tempfile::TempDir,
    base: PathBuf,
    root: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let root = base.join("data");
        fs::create_dir(&root).unwrap();
        Self {
            _tmp: tmp,
            base,
            root,
        }
    }
    fn write(&self, rel: &str, body: &[u8]) {
        let path = self.root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }
    fn p(&self, rel: &str) -> Vec<u8> {
        bytes(&self.root.join(rel))
    }
    fn options(&self) -> Options {
        Options::new(vec![bytes(&self.root)])
    }
}
fn bytes(path: &Path) -> Vec<u8> {
    path.as_os_str().as_encoded_bytes().to_vec()
}
fn event(op: FsEventOp, path: &[u8], inode: u64) -> FsEvent<'_> {
    FsEvent {
        root_id: 0,
        op,
        path,
        event_id: 1,
        inode,
        volume_id: 0,
        is_dir: false,
        refresh_source: true,
    }
}
fn id(e: &Engine, path: &[u8]) -> Option<u32> {
    e.shared.lock().unwrap().index.lookup_path(path)
}
fn hits(e: &Engine, query: &str) -> usize {
    e.query(query.as_bytes()).items.len()
}

// engine/tests/p2_regressions_test.zig:288-350. Preserve the three pairs,
// split apply boundary, both inode identities, and independently seeded lineage.
#[test]
fn p2_30_coalesced_temp_swap_preserves_both_identities_and_lineage() {
    let _serial = serial();
    let f = Fixture::new();
    f.write("alpha.h", b"alpha");
    f.write("beta.h", b"beta");
    let e = Running::new(f.options());
    e.watcher.stop();
    let alpha = f.root.join("alpha.h");
    let beta = f.root.join("beta.h");
    let temp = f.root.join("temp.h");
    let alpha_ino = fs::metadata(&alpha).unwrap().ino();
    let beta_ino = fs::metadata(&beta).unwrap().ino();
    let prior = HashMap::from([
        (alpha.to_str().unwrap().to_owned(), alpha_ino),
        (beta.to_str().unwrap().to_owned(), beta_ino),
    ]);
    fs::rename(&alpha, &temp).unwrap();
    fs::rename(&beta, &alpha).unwrap();
    fs::rename(&temp, &beta).unwrap();
    let raws = [(&alpha, beta_ino), (&temp, alpha_ino), (&beta, alpha_ino)]
        .into_iter()
        .enumerate()
        .map(|(i, (path, inode))| Raw {
            root: 0,
            path: path.to_str().unwrap().to_owned(),
            flags: flag::RENAMED | flag::IS_FILE,
            id: i as u64 + 1,
            inode,
        })
        .collect::<Vec<_>>();
    // Zig buildBatch stats these paths itself. Rust's pure batch builder takes
    // the same post-swap observations explicitly; absent temp stays absent.
    let observed = [&alpha, &beta]
        .into_iter()
        .map(|path| {
            (
                path.to_str().unwrap().to_owned(),
                Observation {
                    inode: fs::metadata(path).unwrap().ino(),
                    exact_name: true,
                },
            )
        })
        .collect::<HashMap<_, _>>();
    let batch = build_batch(
        &raws,
        &[f.root.to_str().unwrap().to_owned()],
        &[false],
        BuildOptions {
            prior: Some(&prior),
            observed: Some(&observed),
        },
    );
    assert_eq!(batch.len(), 6);
    assert_eq!(
        batch
            .iter()
            .filter(|v| v.op == FsEventOp::RenamedFrom)
            .count(),
        3
    );
    let batch_events = events(&batch);
    e.apply_live(&batch_events[..2]);
    e.apply_live(&batch_events[2..]);
    assert_eq!(hits(&e, "alpha"), 1);
    assert_eq!(hits(&e, "beta"), 1);
    assert_eq!(hits(&e, "temp"), 0);
    let alpha_path = bytes(&alpha);
    let beta_path = bytes(&beta);
    assert_eq!(
        e.file_info(id(&e, &alpha_path).unwrap()).unwrap().inode,
        beta_ino
    );
    assert_eq!(
        e.file_info(id(&e, &beta_path).unwrap()).unwrap().inode,
        alpha_ino
    );
    let history = History::init(32);
    history.record_at(1, Kind::Create, b"", &alpha_path);
    history.record_at(2, Kind::Create, b"", &beta_path);
    for (i, pair) in batch_events.as_chunks::<2>().0.iter().enumerate() {
        assert_eq!(pair[0].op, FsEventOp::RenamedFrom);
        assert_eq!(pair[1].op, FsEventOp::RenamedTo);
        history.record_at(3 + (i * 2) as u64, Kind::Rename, pair[0].path, pair[1].path);
    }
    assert!(history.lineage_json(&beta_path).contains("rename"));
    assert_eq!(history.resolve(&alpha_path).unwrap().path, beta_path);
}

// L-02 (proposed — owner to confirm): with the swap's lineage recorded in the
// engine's own history, previous names never add hits. Each final name is one
// hit, the vanished temporary name none, and moves still resolve by lookup.
#[test]
fn l02_swap_lineage_in_engine_history_adds_no_old_name_hits() {
    let _serial = serial();
    let f = Fixture::new();
    f.write("alpha.h", b"alpha");
    f.write("beta.h", b"beta");
    f.write("Draft.md", b"draft");
    let e = Running::new(f.options());
    e.watcher.stop();
    let (alpha, beta, temp) = (f.p("alpha.h"), f.p("beta.h"), f.p("temporary.h"));
    let (draft, fin) = (f.p("Draft.md"), f.p("Final.md"));
    fs::rename(f.root.join("alpha.h"), f.root.join("temporary.h")).unwrap();
    fs::rename(f.root.join("beta.h"), f.root.join("alpha.h")).unwrap();
    fs::rename(f.root.join("temporary.h"), f.root.join("beta.h")).unwrap();
    fs::rename(f.root.join("Draft.md"), f.root.join("Final.md")).unwrap();
    let ino = |rel: &str| fs::metadata(f.root.join(rel)).unwrap().ino();
    let ev = event;
    let (a_ino, b_ino, f_ino) = (ino("beta.h"), ino("alpha.h"), ino("Final.md"));
    e.apply_live(&[
        ev(FsEventOp::RenamedFrom, &alpha, a_ino),
        ev(FsEventOp::RenamedTo, &temp, a_ino),
    ]);
    e.apply_live(&[
        ev(FsEventOp::RenamedFrom, &beta, b_ino),
        ev(FsEventOp::RenamedTo, &alpha, b_ino),
    ]);
    e.apply_live(&[
        ev(FsEventOp::RenamedFrom, &temp, a_ino),
        ev(FsEventOp::RenamedTo, &beta, a_ino),
    ]);
    e.apply_live(&[
        ev(FsEventOp::RenamedFrom, &draft, f_ino),
        ev(FsEventOp::RenamedTo, &fin, f_ino),
    ]);
    for (ts, (from, to)) in [
        (&alpha, &temp),
        (&beta, &alpha),
        (&temp, &beta),
        (&draft, &fin),
    ]
    .into_iter()
    .enumerate()
    {
        e.history.record_at(10 + ts as u64, Kind::Rename, from, to);
    }
    // The lineage is really there, so an old-name row would be possible.
    assert!(!e.history.match_old_basenames(&[b"temporary"]).is_empty());
    assert_eq!(e.history.resolve(&draft).unwrap().path, fin);
    let found = |q: &str| -> Vec<Vec<u8>> {
        let r = e.query(q.as_bytes());
        (0..r.items.len()).map(|i| r.path(i).to_vec()).collect()
    };
    assert_eq!(found("alpha"), [alpha]);
    assert_eq!(found("beta"), [beta]);
    assert_eq!(found("temporary"), Vec::<Vec<u8>>::new());
    assert_eq!(found("Draft"), Vec::<Vec<u8>>::new());
    assert_eq!(found("Final"), [fin]);
}

// engine/src/snapshot_test.zig:372-441 (the ledger formerly named delta.zig).
#[test]
fn apply_fs_events_created_renamed_pair_modified_removed_and_dir_changed() {
    let _serial = serial();
    let f = Fixture::new();
    f.write("existing.txt", b"");
    let mut options = f.options();
    options.app_support_dir = Some(bytes(&f.base.join("support")));
    let e = Running::new(options);
    f.write("newdir/Fresh_File.txt", b"hello");
    let created = f.p("newdir/Fresh_File.txt");
    e.apply_live(&[event(FsEventOp::Created, &created, 0)]);
    assert!(e.status().last_fsevent_ms > 0);
    let first = e.query(b"fresh file");
    let original_id = id(&e, &created).unwrap();
    assert!(first.items.iter().any(|h| h.file_id == original_id));
    let renamed = f.p("newdir/Renamed_File.txt");
    fs::rename(
        f.root.join("newdir/Fresh_File.txt"),
        f.root.join("newdir/Renamed_File.txt"),
    )
    .unwrap();
    let inode = fs::metadata(f.root.join("newdir/Renamed_File.txt"))
        .unwrap()
        .ino();
    e.apply_live(&[
        event(FsEventOp::RenamedFrom, &created, inode),
        event(FsEventOp::RenamedTo, &renamed, inode),
    ]);
    let renamed_id = id(&e, &renamed).unwrap();
    assert!(id(&e, &created).is_none());
    assert!(e.file_info(original_id).is_none() || renamed_id == original_id);
    assert!(
        e.query(b"renamed file")
            .items
            .iter()
            .any(|h| h.file_id == renamed_id)
    );
    assert!(
        !e.query(b"fresh file")
            .items
            .iter()
            .any(|h| h.file_id == renamed_id)
    );
    f.write("newdir/Renamed_File.txt", b"hello world, longer");
    e.apply_live(&[event(FsEventOp::Modified, &renamed, inode)]);
    assert_eq!(e.file_info(renamed_id).unwrap().size, 19);
    fs::remove_file(f.root.join("newdir/Renamed_File.txt")).unwrap();
    e.apply_live(&[event(FsEventOp::Removed, &renamed, inode)]);
    assert!(e.file_info(renamed_id).is_none());
    assert!(
        !e.query(b"renamed file")
            .items
            .iter()
            .any(|h| h.file_id == renamed_id)
    );
    f.write("newdir/late_arrival.txt", b"");
    let dir = f.p("newdir");
    let mut changed = event(FsEventOp::DirChanged, &dir, 0);
    changed.is_dir = true;
    e.apply_live(&[changed]);
    e.wait_idle();
    let late_id = id(&e, &f.p("newdir/late_arrival.txt")).unwrap();
    assert!(
        e.query(b"late arrival")
            .items
            .iter()
            .any(|h| h.file_id == late_id)
    );
}

// engine/tests/volumes_test.zig:308-343. Both removed and modified are child-
// only, with watcher and maintenance stopped before detach: no root event/poll
// may make the premise pass accidentally.
#[test]
fn child_only_events_after_detach_retain_offline_records_and_tags() {
    let _serial = serial();
    struct NonBoot;
    impl Drop for NonBoot {
        fn drop(&mut self) {
            findit_sys::volumes::FORCE_NON_BOOT.store(false, Ordering::Release);
        }
    }
    findit_sys::volumes::FORCE_NON_BOOT.store(true, Ordering::Release);
    let _non_boot = NonBoot;
    for op in [FsEventOp::Removed, FsEventOp::Modified] {
        let f = Fixture::new();
        f.write("vol/docs/report.txt", b"");
        f.write("vol/budget.xlsx", b"");
        f.write("main/report_main.txt", b"");
        let mut opts = Options::new(vec![f.p("vol"), f.p("main")]);
        opts.keep_offline_volumes = true;
        let e = Running::new(opts);
        e.watcher.stop();
        e.stop.store(true, Ordering::Release);
        if let Some(thread) = e.maint_thread.lock().unwrap().take() {
            thread.join().unwrap();
        }
        let report = f.p("vol/docs/report.txt");
        let original_id = id(&e, &report).unwrap();
        let mut tags = findit_sys::tags::RawTags::default();
        tags.push(b"retained");
        e.shared.lock().unwrap().tags.put(original_id, &tags);
        fs::rename(f.root.join("vol"), f.root.join("vol.ejected")).unwrap();
        e.apply_live(&[event(op, &report, 0)]);
        assert_eq!(e.status().volumes_offline, 1);
        assert!(
            !e.query(b"report")
                .items
                .iter()
                .any(|h| h.file_id == original_id)
        );
        let offline = e.query(b"tag:retained report is:offline");
        let hit = offline
            .items
            .iter()
            .find(|h| h.file_id == original_id)
            .unwrap();
        assert_ne!(hit.file_flags & (1 << 4), 0);
        assert_eq!(id(&e, &report), Some(original_id));
        let mounted = f.p("main/report_main.txt");
        fs::remove_file(f.root.join("main/report_main.txt")).unwrap();
        let mut missing = event(op, &mounted, 0);
        missing.root_id = 1;
        e.apply_live(&[missing]);
        assert!(id(&e, &mounted).is_none());
    }
}

fn offline_change_after_cursor_recovery(restore_failure: bool) {
    let f = Fixture::new();
    f.write("first/original.txt", b"first");
    f.write("second/original.txt", b"second");
    let first = f.root.join("first");
    let second = f.root.join("second");
    let support = f.base.join("support");
    let mut options = Options::new(vec![bytes(&first), bytes(&second)]);
    options.persist = true;
    options.app_support_dir = Some(bytes(&support));
    let mut table = format!(
        "{} 1 {}\n",
        fs::metadata(&first).unwrap().dev(),
        first.to_str().unwrap()
    );
    if restore_failure {
        table.push_str(&format!(
            "{} 1 {}\n",
            fs::metadata(&second).unwrap().dev(),
            second.to_str().unwrap()
        ));
    }
    {
        let e = Running::new(options.clone());
        e.watcher.stop();
        e.wait_idle();
        e.set_fsevents_table(table.as_bytes());
        e.compact_now().unwrap();
    }
    f.write("second/offlineonly.txt", b"created while stopped");
    if restore_failure {
        let cursor = support.join("index/fsevents.cursor");
        match fs::remove_file(&cursor) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => panic!("cursor removal failed: {:?}", e.kind()),
        }
        fs::create_dir(cursor).unwrap();
    }
    // Stop immediately after create, before waiting: only startup reconciliation
    // may recover the offline mutation, not a later live event.
    let e = Running(Engine::create(options).unwrap());
    e.watcher.stop();
    e.wait_idle();
    let result = e.query(b"offlineonly");
    assert_eq!(result.items.len(), 1);
    assert_eq!(
        result.items[0].file_id,
        id(&e, &f.p("second/offlineonly.txt")).unwrap()
    );
}

#[test]
fn a_root_without_a_replay_cursor_recovers_offline_changes() {
    let _serial = serial();
    offline_change_after_cursor_recovery(false);
}

#[test]
fn failed_cursor_restoration_recovers_offline_changes() {
    let _serial = serial();
    offline_change_after_cursor_recovery(true);
}

// engine/tests/content_test.zig:570-620, including private read_only and
// bodies_indexed assertions unavailable through the ABI status struct.
#[test]
fn read_only_content_logs_live_paths_and_does_not_write_bodies() {
    let _serial = serial();
    let f = Fixture::new();
    f.write("a.txt", b"hello budget\n");
    let mut options = f.options();
    options.persist = true;
    options.index_content = true;
    options.app_support_dir = Some(bytes(&f.base.join("support")));
    {
        let e = Running::new(options.clone());
        e.compact_now().unwrap();
    }
    options.external_content = true;
    let e = Running::new(options);
    let content = e.shared.lock().unwrap().content.clone().unwrap();
    assert!(content.read_only);
    assert_eq!(content.bodies_indexed.load(Ordering::Acquire), 0);
    f.write("live.txt", b"live body\n");
    let live = f.p("live.txt");
    e.apply_live(&[event(FsEventOp::Created, &live, 0)]);
    let log = fs::read(f.base.join("support/index/content-delta.log")).unwrap();
    assert!(log.windows(live.len()).any(|w| w == live));
    assert!(log.contains(&b'+'));
    assert_eq!(content.bodies_indexed.load(Ordering::Acquire), 0);
}

// engine/tests/oneshot_query_test.zig:316-341, preserving the truly read-only
// snapshot reopen in addition to the ABI test's production metadata event.
#[test]
fn finder_tags_metadata_events_survive_read_only_snapshot_reopen() {
    let _serial = serial();
    let f = Fixture::new();
    f.write("docs/invoice-42.md", b"");
    let mut options = f.options();
    options.persist = true;
    options.app_support_dir = Some(bytes(&f.base.join("support")));
    {
        let e = Running::new(options.clone());
        let path = f.p("docs/invoice-42.md");
        let cpath = std::ffi::CString::new(path.clone()).unwrap();
        let value =
            b"<?xml version=\"1.0\"?><plist><array><string>Invoice</string></array></plist>";
        assert_eq!(
            findit_sys::xattr::set(&cpath, c"com.apple.metadata:_kMDItemUserTags", value),
            0
        );
        e.apply_live(&[event(FsEventOp::Modified, &path, 0)]);
        assert_eq!(hits(&e, "tag:invoice"), 1);
        assert_eq!(
            e.query(b"tag:invoice").items[0].file_id,
            id(&e, &path).unwrap()
        );
        e.compact_now().unwrap();
    }
    options.roots.clear();
    options.read_only = true;
    let reader = Running::new(options);
    let restored = reader.query(b"tag:invoice");
    assert_eq!(restored.items.len(), 1);
    assert_eq!(
        restored.items[0].file_id,
        id(&reader, &f.p("docs/invoice-42.md")).unwrap()
    );
}

// Reindex clears the old identity before a delayed removal batch can arrive.
// Hold shared across the delete/clear to force that ordering without sleeps.
#[test]
fn delayed_delete_after_reindex_clear_keeps_history_without_search_hits() {
    let _serial = serial();
    let f = Fixture::new();
    f.write("Ghost.md", b"gone");
    f.write("keep.md", b"kept");
    let e = Running::new(f.options());
    let ghost = f.p("Ghost.md");
    assert!(id(&e, &ghost).is_some());
    {
        let mut shared = e.shared.lock().unwrap();
        fs::remove_file(f.root.join("Ghost.md")).unwrap();
        shared.index.clear();
    }
    e.apply_live(&[event(FsEventOp::Removed, &ghost, 0)]);
    let resolved = e.history.resolve(&ghost).expect("delayed delete history");
    assert_eq!(resolved.path, ghost);
    assert!(resolved.deleted);
    assert_eq!(
        hits(&e, "Ghost"),
        0,
        "deleted history is not a search result"
    );

    // An unindexed ignored path must not be admitted just because it vanished.
    let ignored = f.p(".ignored.md");
    e.apply_live(&[event(FsEventOp::Removed, &ignored, 0)]);
    assert!(e.history.resolve(&ignored).is_none());
    let outside = bytes(&f.base.join("outside.md"));
    e.apply_live(&[event(FsEventOp::Removed, &outside, 0)]);
    assert!(e.history.resolve(&outside).is_none());
}
