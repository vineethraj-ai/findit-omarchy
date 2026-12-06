//! rfrust item 5 and L1: `preview_text` and plain-text snippets read an
//! indexed file through one descriptor opened with `O_NOFOLLOW` and checked
//! with `fstat` (regular file, the indexed inode). A file swapped for a
//! symlink, another file or a FIFO after it was indexed is refused, not
//! followed; and a secret cut by the preview limit is blanked whole.
use findit_engine::{Engine, Options};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::Arc;

fn engine(root: &Path) -> Arc<Engine> {
    let mut options = Options::new(vec![root.as_os_str().as_bytes().to_vec()]);
    options.index_tags = false;
    let e = Engine::create(options).unwrap();
    e.wait_idle();
    // Keep the index as it was: the swaps below are not applied as events.
    e.watcher.stop();
    e
}

fn id(e: &Engine, p: &Path) -> u32 {
    e.shared
        .lock()
        .unwrap()
        .index
        .lookup_path(p.as_os_str().as_bytes())
        .unwrap()
}

#[test]
fn preview_and_snippets_refuse_a_file_swapped_after_indexing() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let root = base.join("tree");
    std::fs::create_dir_all(&root).unwrap();
    let outside = base.join("private.txt");
    std::fs::write(&outside, "needle PRIVATE-OUTSIDE body\n").unwrap();
    for name in ["link.txt", "other.txt", "fifo.txt", "kept.txt"] {
        std::fs::write(root.join(name), format!("needle {name}\n")).unwrap();
    }
    let e = engine(&root);
    let raw = |p: &Path| p.as_os_str().as_bytes().to_vec();
    let kept = root.join("kept.txt");
    let ok = e.preview_text(&raw(&kept), 1024).unwrap();
    assert_eq!(ok.text, "needle kept.txt\n");
    assert!(
        e.content_snippets_json(id(&e, &kept), b"needle")
            .unwrap()
            .contains("needle")
    );

    // Swapped for a symlink to a file outside the indexed tree.
    let link = root.join("link.txt");
    let link_id = id(&e, &link);
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(&outside, &link).unwrap();
    let preview = e.preview_text(&raw(&link), 1024);
    assert!(preview.is_err(), "followed the symlink: {preview:?}");
    let snippets = e.content_snippets_json(link_id, b"needle");
    assert!(
        snippets.as_ref().map_or(true, |j| !j.contains("PRIVATE")),
        "{snippets:?}"
    );
    assert!(snippets.is_err());

    // Replaced by another file (a different inode) under the same name.
    let other = root.join("other.txt");
    let other_id = id(&e, &other);
    std::fs::rename(&outside, &other).unwrap();
    assert!(e.preview_text(&raw(&other), 1024).is_err());
    assert!(e.content_snippets_json(other_id, b"needle").is_err());

    // Replaced by a FIFO: refused without blocking on the open.
    let fifo = root.join("fifo.txt");
    std::fs::remove_file(&fifo).unwrap();
    assert!(
        std::process::Command::new("/usr/bin/mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    let started = std::time::Instant::now();
    assert!(e.preview_text(&raw(&fifo), 1024).is_err());
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
    e.destroy();
}

#[test]
fn preview_blanks_a_secret_cut_by_the_byte_limit() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let path = root.join("notes.txt");
    let body = format!(
        "{} AKIAABCDEFGHIJKLMNOP ghp_{} tail\n",
        "word ".repeat(8),
        "Z".repeat(8)
    );
    std::fs::write(&path, &body).unwrap();
    let e = engine(&root);
    let at = body.find("AKIA").unwrap();
    for max in at + 1..at + 30 {
        let preview = e.preview_text(path.as_os_str().as_bytes(), max).unwrap();
        assert!(preview.truncated);
        assert_eq!(preview.text.len(), max);
        assert!(preview.text.starts_with("word word"));
        assert!(
            !preview.text.contains("AK") && !preview.text.contains("ghp_Z"),
            "max {max}: {:?}",
            preview.text
        );
    }
    e.destroy();
}
