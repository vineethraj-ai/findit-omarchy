//! `engine/tests/events_fix_test.zig`: live batches applied through `apply_live`.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use findit_core::delta::{FsEvent, FsEventOp};
use findit_engine::{Engine, Options};

fn ev<'a>(op: FsEventOp, path: &'a [u8], inode: u64, is_dir: bool) -> FsEvent<'a> {
    FsEvent {
        root_id: 0,
        op,
        path,
        event_id: 1,
        inode,
        volume_id: 0,
        is_dir,
        refresh_source: false,
    }
}

fn hits(e: &Engine, q: &str) -> usize {
    e.query(q.as_bytes()).items.len()
}

fn indexed(e: &Engine, path: &[u8]) -> bool {
    e.shared.lock().unwrap().index.lookup_path(path).is_some()
}

fn inode_of(path: &Path) -> u64 {
    std::fs::symlink_metadata(path).unwrap().ino()
}

struct Tree {
    root: PathBuf,
}

impl Tree {
    fn new() -> Self {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("findit-events-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("docs")).unwrap();
        std::fs::write(root.join("docs/keep.txt"), b"v1\n").unwrap();
        std::fs::write(root.join("docs/d9.md"), b"nine\n").unwrap();
        let root = root.canonicalize().unwrap();
        Self { root }
    }
    fn p(&self, rel: &str) -> Vec<u8> {
        self.root
            .join(rel)
            .to_string_lossy()
            .into_owned()
            .into_bytes()
    }
}
impl Drop for Tree {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn engine(root: &[u8]) -> std::sync::Arc<Engine> {
    let e = Engine::create(Options {
        roots: vec![root.to_vec()],
        ..Options::default()
    })
    .unwrap();
    e.wait_idle();
    e
}

use std::os::unix::fs::MetadataExt;

#[test]
fn atomic_save_keeps_the_saved_file() {
    let t = Tree::new();
    let e = engine(t.root.to_string_lossy().as_bytes());
    let keep = t.p("docs/keep.txt");
    let tmp = t.p("docs/keep.txt.tmp");
    assert_eq!(hits(&e, "keep"), 1);
    std::fs::write(t.root.join("docs/keep.txt.tmp"), b"v2 is longer\n").unwrap();
    let moved = inode_of(&t.root.join("docs/keep.txt.tmp"));
    std::fs::rename(
        t.root.join("docs/keep.txt.tmp"),
        t.root.join("docs/keep.txt"),
    )
    .unwrap();
    e.apply_live(&[
        ev(FsEventOp::RenamedFrom, &tmp, moved, false),
        ev(FsEventOp::RenamedTo, &keep, moved, false),
    ]);
    e.wait_idle();
    assert_eq!(hits(&e, "keep"), 1);
    assert!(indexed(&e, &keep));
    assert!(!indexed(&e, &tmp));

    std::fs::write(t.root.join("docs/keep.txt.tmp"), b"v3\n").unwrap();
    std::fs::rename(
        t.root.join("docs/keep.txt.tmp"),
        t.root.join("docs/keep.txt"),
    )
    .unwrap();
    e.apply_live(&[
        ev(FsEventOp::RenamedFrom, &tmp, 0, false),
        ev(FsEventOp::RenamedFrom, &keep, 0, false),
    ]);
    e.wait_idle();
    assert_eq!(hits(&e, "keep"), 1);
    assert!(indexed(&e, &keep));

    std::fs::remove_file(t.root.join("docs/keep.txt")).unwrap();
    e.apply_live(&[ev(FsEventOp::Removed, &keep, 0, false)]);
    e.wait_idle();
    assert_eq!(hits(&e, "keep"), 0);
    assert!(!indexed(&e, &keep));
}

#[test]
fn rename_onto_an_indexed_name_retires_the_clobbered_record() {
    let t = Tree::new();
    let e = engine(t.root.to_string_lossy().as_bytes());
    let keep = t.p("docs/keep.txt");
    let d9 = t.p("docs/d9.md");
    assert!(indexed(&e, &keep) && indexed(&e, &d9));
    let moved = inode_of(&t.root.join("docs/d9.md"));
    std::fs::rename(t.root.join("docs/d9.md"), t.root.join("docs/keep.txt")).unwrap();
    e.apply_live(&[
        ev(FsEventOp::RenamedFrom, &d9, moved, false),
        ev(FsEventOp::RenamedTo, &keep, moved, false),
    ]);
    e.wait_idle();
    assert!(!indexed(&e, &d9));
    assert!(indexed(&e, &keep));
    assert_eq!(hits(&e, "keep"), 1);
}

#[test]
fn case_only_rename_leaves_one_name() {
    let t = Tree::new();
    let e = engine(t.root.to_string_lossy().as_bytes());
    let lower = t.p("docs/d9.md");
    let upper = t.p("docs/D9.MD");
    let ino = inode_of(&t.root.join("docs/d9.md"));
    std::fs::rename(t.root.join("docs/d9.md"), t.root.join("docs/D9.MD")).unwrap();
    if std::fs::symlink_metadata(t.root.join("docs/d9.md")).is_err() {
        return; // case-sensitive volume
    }
    e.apply_live(&[
        ev(FsEventOp::RenamedFrom, &lower, ino, false),
        ev(FsEventOp::RenamedTo, &upper, ino, false),
    ]);
    e.wait_idle();
    assert_eq!(hits(&e, "d9"), 1);
    assert!(indexed(&e, &upper));
    assert!(!indexed(&e, &lower));
    e.apply_live(&[
        ev(FsEventOp::Created, &lower, ino, false),
        ev(FsEventOp::Created, &upper, ino, false),
    ]);
    e.wait_idle();
    assert_eq!(hits(&e, "d9"), 1);
    assert!(!indexed(&e, &lower));
}

#[test]
fn live_events_honour_finditignore() {
    let t = Tree::new();
    std::fs::write(t.root.join(".finditignore"), b"build/\n*.log\n").unwrap();
    std::fs::create_dir_all(t.root.join("build")).unwrap();
    std::fs::create_dir_all(t.root.join("sub/build")).unwrap();
    let e = engine(t.root.to_string_lossy().as_bytes());
    assert_eq!(hits(&e, "ext:log"), 0);
    std::fs::write(t.root.join("build/new.o"), b"").unwrap();
    std::fs::write(t.root.join("docs/fresh.log"), b"").unwrap();
    std::fs::write(t.root.join("sub/build/deep.o"), b"").unwrap();
    let new_o = t.p("build/new.o");
    let fresh = t.p("docs/fresh.log");
    let deep = t.p("sub/build/deep.o");
    e.apply_live(&[
        ev(FsEventOp::Created, &new_o, 0, false),
        ev(FsEventOp::Created, &fresh, 0, false),
        ev(FsEventOp::Created, &deep, 0, false),
    ]);
    e.wait_idle();
    assert_eq!(hits(&e, "new.o"), 0);
    assert_eq!(hits(&e, "fresh.log"), 0);
    assert_eq!(hits(&e, "deep.o"), 0);
    let d9 = t.p("docs/d9.md");
    let hidden = t.p("build/d9.md");
    assert!(indexed(&e, &d9));
    let ino = inode_of(&t.root.join("docs/d9.md"));
    std::fs::rename(t.root.join("docs/d9.md"), t.root.join("build/d9.md")).unwrap();
    e.apply_live(&[
        ev(FsEventOp::RenamedFrom, &d9, ino, false),
        ev(FsEventOp::RenamedTo, &hidden, ino, false),
    ]);
    e.wait_idle();
    assert_eq!(hits(&e, "d9"), 0);
    assert!(!indexed(&e, &hidden));
    std::fs::write(t.root.join("docs/ok.txt"), b"").unwrap();
    let ok = t.p("docs/ok.txt");
    e.apply_live(&[ev(FsEventOp::Created, &ok, 0, false)]);
    e.wait_idle();
    assert_eq!(hits(&e, "ok.txt"), 1);
}

#[test]
fn root_deleted_and_recreated_is_indexed_again() {
    let t = Tree::new();
    let sub = t.p("docs");
    let e = engine(&sub);
    assert_eq!(hits(&e, "keep"), 1);
    std::fs::remove_dir_all(t.root.join("docs")).unwrap();
    e.apply_live(&[ev(FsEventOp::MustRescan, &sub, 0, true)]);
    let deadline = Instant::now() + Duration::from_secs(4);
    while hits(&e, "keep") != 0 {
        assert!(
            Instant::now() < deadline,
            "root removal did not clear the index"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    std::fs::create_dir_all(t.root.join("docs")).unwrap();
    std::fs::write(t.root.join("docs/back.txt"), b"again\n").unwrap();
    e.apply_live(&[ev(FsEventOp::MustRescan, &sub, 0, true)]);
    let deadline = Instant::now() + Duration::from_secs(4);
    while hits(&e, "back.txt") != 1 {
        assert!(
            Instant::now() < deadline,
            "recreated root was not reindexed"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    std::fs::write(t.root.join("docs/back2.txt"), b"").unwrap();
    let b2 = t.p("docs/back2.txt");
    e.apply_live(&[ev(FsEventOp::Created, &b2, 0, false)]);
    e.wait_idle();
    assert_eq!(hits(&e, "back2.txt"), 1);
}
