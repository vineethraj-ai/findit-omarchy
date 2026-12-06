//! Engine-side helper split from `oneshot_helper_test.zig` (first four tests),
//! plus `content_test.zig`'s remap regression. Its ABI-constructor case lives in
//! findit-ffi's ABI tests so all raw handles stay in the FFI crate.
#![forbid(unsafe_code)]
use findit_bins::RunningEngine;
use findit_core::delta::{FsEvent, FsEventOp};
use findit_engine::{content_indexer, engine::Options, search::SearchResult};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    support: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let root = base.join("tree");
        let support = base.join("support");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&support).unwrap();
        fs::write(
            root.join("alpha.txt"),
            b"the quarterly budget needle lives here\n",
        )
        .unwrap();
        fs::write(root.join("beta.txt"), b"unrelated prose about gardening\n").unwrap();
        Self {
            _temp: temp,
            root,
            support,
        }
    }
    fn app_options(&self) -> Options {
        Options {
            app_support_dir: Some(self.support.as_os_str().as_bytes().to_vec()),
            persist: true,
            ..Options::new(vec![self.root.as_os_str().as_bytes().to_vec()])
        }
    }
    fn reader_options(&self) -> Options {
        Options {
            app_support_dir: Some(self.support.as_os_str().as_bytes().to_vec()),
            read_only: true,
            persist: true,
            index_content: true,
            ..Options::new(Vec::new())
        }
    }
    fn helper(&self) -> RunningEngine {
        let mut options = self.reader_options();
        options.content_writer = true;
        RunningEngine::create(options).unwrap()
    }
    fn seed(&self) {
        let app = RunningEngine::create(self.app_options()).unwrap();
        app.wait_idle();
    }
}
fn has(result: &SearchResult, suffix: &[u8]) -> bool {
    (0..result.items.len()).any(|i| result.path(i).ends_with(suffix))
}
fn indexed(helper: &RunningEngine) {
    helper
        .shared
        .lock()
        .unwrap()
        .content
        .as_ref()
        .unwrap()
        .request_scan();
    let deadline = Instant::now() + Duration::from_secs(3);
    while helper.status().content_files < 2 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(helper.status().content_files >= 2);
}
#[test]
fn content_writer_engine_indexes_bodies_without_taking_writer_lock() {
    let fixture = Fixture::new();
    fixture.seed();
    let helper = fixture.helper();
    assert!(
        !helper
            .shared
            .lock()
            .unwrap()
            .content
            .as_ref()
            .unwrap()
            .read_only
    );
    indexed(&helper);
    let app = RunningEngine::create(fixture.app_options()).unwrap();
    app.wait_idle();
    assert!(has(&app.query(b"alpha"), b"alpha.txt"));
}
#[test]
fn reader_searches_bodies_the_writer_committed() {
    let fixture = Fixture::new();
    fixture.seed();
    {
        let helper = fixture.helper();
        indexed(&helper);
    }
    let reader = RunningEngine::create(fixture.reader_options()).unwrap();
    assert!(
        reader
            .shared
            .lock()
            .unwrap()
            .content
            .as_ref()
            .unwrap()
            .read_only
    );
    let result = reader.query(b"content:needle");
    assert_eq!(result.filter_error, 0);
    assert!(has(&result, b"alpha.txt"));
    assert!(!has(&result, b"beta.txt"));
}
#[test]
fn losing_body_index_degrades_content_but_never_name_search() {
    let fixture = Fixture::new();
    fixture.seed();
    let app = RunningEngine::create(fixture.app_options()).unwrap();
    app.wait_idle();
    let names = app.query(b"alpha");
    assert_eq!(names.filter_error, 0);
    assert!(has(&names, b"alpha.txt"));
    assert!(app.query(b"ext:txt").items.len() >= 2);
    assert_ne!(app.query(b"content:needle").filter_error, 0);
    let mixed = app.query(b"alpha content:needle");
    assert_ne!(mixed.filter_error, 0);
    assert!(has(&mixed, b"alpha.txt"));
}
#[test]
fn restarted_writer_keeps_previous_commits() {
    let fixture = Fixture::new();
    fixture.seed();
    {
        let first = fixture.helper();
        indexed(&first);
    }
    let second = fixture.helper();
    assert!(second.status().content_files >= 2);
    let reader = RunningEngine::create(fixture.reader_options()).unwrap();
    assert!(has(&reader.query(b"content:needle"), b"alpha.txt"));
}
#[test]
fn remap_snapshot_sees_snapshot_published_after_helper_launched() {
    let fixture = Fixture::new();
    {
        let app = RunningEngine::create(fixture.app_options()).unwrap();
        app.wait_idle();
        app.compact_now().unwrap();
    }
    let helper = fixture.helper();
    helper.wait_idle();
    let generation = helper.snapshot_gen.load(Ordering::Acquire);
    let fresh = fixture.root.join("fresh-remap.txt");
    {
        fs::write(&fresh, b"freshremapfile\n").unwrap();
        let app = RunningEngine::create(fixture.app_options()).unwrap();
        app.wait_idle();
        app.apply_live(&[FsEvent {
            root_id: 0,
            op: FsEventOp::Created,
            path: fresh.as_os_str().as_bytes(),
            event_id: 9,
            inode: 0,
            volume_id: 0,
            is_dir: false,
            refresh_source: false,
        }]);
        app.compact_now().unwrap();
        assert!(app.snapshot_gen.load(Ordering::Acquire) > generation);
    }
    content_indexer::remap_snapshot(&helper).unwrap();
    helper.wait_idle();
    assert!(helper.snapshot_gen.load(Ordering::Acquire) > generation);
    assert!(
        helper
            .shared
            .lock()
            .unwrap()
            .index
            .lookup_path(fresh.as_os_str().as_bytes())
            .is_some()
    );
}
#[test]
fn remap_reads_primary_only_and_preserves_current_generation_on_error() {
    let fixture = Fixture::new();
    fixture.seed();
    let helper = fixture.helper();
    helper.wait_idle();
    let generation = helper.snapshot_gen.load(Ordering::Acquire);
    let index = fixture.support.join("index");
    fs::copy(index.join("snapshot.fndt"), index.join("snapshot.fndt.bak")).unwrap();
    fs::remove_file(index.join("snapshot.fndt")).unwrap();
    let error = content_indexer::remap_snapshot(&helper).unwrap_err();
    assert!(
        matches!(&error,content_indexer::RemapError::Snapshot(findit_core::snapshot::VerifyError::Io(error)) if error.kind()==std::io::ErrorKind::NotFound)
    );
    assert_eq!(helper.snapshot_gen.load(Ordering::Acquire), generation);
    assert!(has(&helper.query(b"alpha"), b"alpha.txt"));
    assert!(index.join("snapshot.fndt.bak").is_file());
}
