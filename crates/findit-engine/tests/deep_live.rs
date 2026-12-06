//! rfrust M2: live events on files whose absolute path is longer than
//! `PATH_MAX` (1024 bytes). The walk indexes them through relative opens
//! (M2-108); a live event used to `lstat` the absolute path, fail with
//! `ENAMETOOLONG`, and delete the file (modify) or miss it (create). Also the
//! walk-overlap re-check of such a path. Reviewer test, expected (1, 1).
use findit_core::delta::{FsEvent, FsEventOp};
use findit_engine::engine::{Engine, Options};
use std::os::unix::ffi::OsStrExt;
use std::process::Command;

const DEPTH: usize = 110;

/// `root/deeplevel/…/deeplevel` (110 levels), created relatively.
fn deep_dir(root: &std::path::Path) -> Vec<u8> {
    let script = format!(
        "cd \"$1\" && i=0; while [ $i -lt {DEPTH} ]; do mkdir -p deeplevel && cd deeplevel || exit 1; i=$((i+1)); done"
    );
    assert!(
        Command::new("/bin/sh")
            .args(["-c", &script, "sh"])
            .arg(root)
            .status()
            .unwrap()
            .success()
    );
    let mut p = root.as_os_str().as_bytes().to_vec();
    for _ in 0..DEPTH {
        p.extend_from_slice(b"/deeplevel");
    }
    p
}

/// Writes (or removes, `None`) `name` in the deep folder, relatively.
fn deep_write(root: &std::path::Path, name: &str, body: Option<&str>) {
    let action = match body {
        Some(body) => format!("printf '%s' '{body}' > {name}"),
        None => format!("rm -f {name}"),
    };
    let script = format!(
        "cd \"$1\" && i=0; while [ $i -lt {DEPTH} ]; do cd deeplevel || exit 1; i=$((i+1)); done; {action}"
    );
    assert!(
        Command::new("/bin/sh")
            .args(["-c", &script, "sh"])
            .arg(root)
            .status()
            .unwrap()
            .success()
    );
}

fn event(op: FsEventOp, path: &[u8], id: u64) -> FsEvent<'_> {
    FsEvent {
        root_id: 0,
        op,
        path,
        event_id: id,
        inode: 0,
        volume_id: 0,
        is_dir: false,
        refresh_source: false,
    }
}

#[test]
fn review_live_event_on_deep_file_keeps_it() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let dir = deep_dir(&root);
    deep_write(&root, "deep-leaf-marker.txt", Some("hi"));
    let file = [dir.clone(), b"/deep-leaf-marker.txt".to_vec()].concat();
    assert!(file.len() > 1100);
    let e = Engine::create(Options::new(vec![root.as_os_str().as_bytes().to_vec()])).unwrap();
    e.wait_idle();
    e.watcher.stop();
    assert_eq!(
        e.query(b"deep-leaf-marker").items.len(),
        1,
        "indexed by the walk"
    );
    // The user edits the file: FSEvents reports it modified.
    deep_write(&root, "deep-leaf-marker.txt", Some("edited"));
    e.apply_live(&[event(FsEventOp::Modified, &file, 1)]);
    e.wait_idle();
    let after_modify = e.query(b"deep-leaf-marker").items.len();
    // A sibling is created in the deep folder.
    let sib = [dir.clone(), b"/deep-sibling-new.txt".to_vec()].concat();
    deep_write(&root, "deep-sibling-new.txt", Some("x"));
    e.apply_live(&[event(FsEventOp::Created, &sib, 2)]);
    e.wait_idle();
    let sibling = e.query(b"deep-sibling-new").items.len();
    // A real removal still removes.
    deep_write(&root, "deep-sibling-new.txt", None);
    e.apply_live(&[event(FsEventOp::Removed, &sib, 3)]);
    e.wait_idle();
    let removed = e.query(b"deep-sibling-new").items.len();
    e.destroy();
    assert_eq!(
        (after_modify, sibling),
        (1, 1),
        "after modify / new sibling"
    );
    assert_eq!(removed, 0, "a deep file that is gone is removed");
}

/// rfrust L4: the depth-limited folder count describes the last scan; it
/// used to grow with every rescan of the same tree.
#[test]
fn depth_limited_count_is_per_scan() {
    use std::sync::atomic::Ordering;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let script =
        "cd \"$1\" && i=0; while [ $i -lt 131 ]; do mkdir -p d && cd d || exit 1; i=$((i+1)); done";
    assert!(
        Command::new("/bin/sh")
            .args(["-c", script, "sh"])
            .arg(&root)
            .status()
            .unwrap()
            .success()
    );
    let e = Engine::create(Options::new(vec![root.as_os_str().as_bytes().to_vec()])).unwrap();
    e.wait_idle();
    let first = e.dirs_depth_limited.load(Ordering::Acquire);
    assert!(first >= 1);
    for _ in 0..2 {
        e.reindex();
        e.wait_idle();
    }
    let after = e.dirs_depth_limited.load(Ordering::Acquire);
    e.destroy();
    assert_eq!(after, first, "two more full scans of the same tree");
}
