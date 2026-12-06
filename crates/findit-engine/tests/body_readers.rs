//! rfrust H1: the app (`external_content`) keeps long-lived read-only
//! connections to the content store the helper process writes. They must see
//! every commit the helper makes after they opened, follow a store the helper
//! discarded and recreated, and recover from a damaged verdict instead of
//! giving up `content:` for the session.
use findit_engine::{Engine, Options};
use findit_store::content::Store;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;

fn options(root: &Path, support: &Path) -> Options {
    let mut options = Options::new(vec![root.as_os_str().as_encoded_bytes().to_vec()]);
    options.app_support_dir = Some(support.as_os_str().as_encoded_bytes().to_vec());
    options.persist = true;
    options.index_content = true;
    options.index_tags = false;
    options.external_content = true;
    options
}

/// What the helper does: open the store as its writer, add bodies, close.
fn helper_put(support: &Path, bodies: &[(&Path, &str)]) {
    let store = Store::open(Some(support), true, 0).unwrap();
    for (path, body) in bodies {
        let meta = std::fs::metadata(path).unwrap();
        store
            .put_body(
                path.as_os_str().as_encoded_bytes(),
                1,
                meta.len(),
                0,
                body.as_bytes(),
                None,
            )
            .unwrap();
    }
}

fn hits(e: &Engine, q: &str) -> usize {
    e.query(q.as_bytes()).items.len()
}

#[test]
fn app_reader_follows_helper_commits_replacement_and_damage() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let root = base.join("tree");
    std::fs::create_dir_all(&root).unwrap();
    let support = base.join("support");
    let (a, b, c) = (root.join("a.txt"), root.join("b.txt"), root.join("c.txt"));
    for p in [&a, &b, &c] {
        std::fs::write(p, "x\n").unwrap();
    }
    // The helper has written a store and exited: no -wal beside it.
    helper_put(&support, &[(&a, "alpha quokka\n")]);
    let db = support.join("index").join(findit_store::content::DB_NAME);
    assert!(!findit_store::ro::wal_present(&db));

    let e: Arc<Engine> = Engine::create(options(&root, &support)).unwrap();
    e.wait_idle();
    assert_eq!(hits(&e, "content:alpha"), 1, "reader opened");
    assert!(e.shared.lock().unwrap().content.as_ref().unwrap().read_only);

    // The helper runs again while the app's reader stays open. An immutable
    // reader (the L-01 one-shot mode) never saw this commit.
    helper_put(&support, &[(&b, "beta quokka\n")]);
    assert_eq!(
        hits(&e, "content:beta"),
        1,
        "commit after the reader opened"
    );
    assert_eq!(hits(&e, "content:quokka"), 2);

    // The helper discards the store and rebuilds it with different bodies.
    findit_store::health::discard(&db).unwrap();
    helper_put(&support, &[(&c, "gamma quokka\n")]);
    let reopens = e.body_reader_reopens.load(Ordering::Acquire);
    assert_eq!(hits(&e, "content:gamma"), 1, "the new file is read");
    assert_eq!(hits(&e, "content:alpha"), 0, "not the unlinked old file");
    assert!(e.body_reader_reopens.load(Ordering::Acquire) > reopens);

    // SQLite reported the store damaged (for example mid-rebuild): the
    // reader is retried after the back-off instead of disabling `content:`.
    e.shared
        .lock()
        .unwrap()
        .content
        .as_ref()
        .unwrap()
        .corrupt
        .store(true, Ordering::Release);
    assert!(e.content_is_damaged());
    std::thread::sleep(std::time::Duration::from_millis(
        findit_engine::engine::BODY_READER_RETRY_MS + 100,
    ));
    assert_eq!(hits(&e, "content:gamma"), 1);
    assert!(
        !e.content_is_damaged(),
        "a reopened healthy store clears it"
    );
    e.destroy();
}

/// rfrust M1: a writer that finds the store looking damaged by the cheap
/// open-time check does not discard it while another process has it open
/// (its verdict may describe a file mid-checkpoint); with nobody else
/// connected, a confirmed verdict still discards and rebuilds it.
#[test]
fn writer_does_not_discard_a_store_another_process_has_open() {
    use std::io::{BufRead, Write};
    use std::os::unix::fs::MetadataExt;
    use std::process::{Command, Stdio};
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let root = base.join("tree");
    std::fs::create_dir_all(&root).unwrap();
    let a = root.join("a.txt");
    std::fs::write(&a, "alpha quokka\n").unwrap();
    let support = base.join("support");
    helper_put(&support, &[(&a, "alpha quokka\n")]);
    let db = support.join("index").join(findit_store::content::DB_NAME);
    let mut child = Command::new("/usr/bin/sqlite3")
        .arg(&db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    writeln!(stdin, "SELECT count(*) FROM meta;").unwrap();
    let mut line = String::new();
    std::io::BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(line.trim(), "1");
    // While that process has it open, the cheap check reports the store
    // damaged (here: its header no longer reads as SQLite).
    {
        use std::io::{Seek, SeekFrom};
        let mut f = std::fs::OpenOptions::new().write(true).open(&db).unwrap();
        f.seek(SeekFrom::Start(0)).unwrap();
        f.write_all(&[0xde; 16]).unwrap();
    }
    assert!(matches!(
        findit_store::health::check(&db),
        findit_store::health::DbHealth::Corrupt(_)
    ));
    let ino = std::fs::metadata(&db).unwrap().ino();
    let mut opts = options(&root, &support);
    opts.external_content = false;
    let e = Engine::create(opts.clone()).unwrap();
    e.wait_idle();
    let kept = std::fs::metadata(&db).map(|m| m.ino()).ok();
    let rebuilds = e.content_rebuilds.load(Ordering::Acquire);
    e.destroy();
    drop(stdin);
    child.wait().unwrap();
    assert_eq!(
        kept,
        Some(ino),
        "not discarded while another process has it open"
    );
    assert_eq!(rebuilds, 0);
    // Nobody else connected: the damage is confirmed and the store rebuilt.
    let e = Engine::create(opts).unwrap();
    e.wait_idle();
    assert_eq!(e.content_rebuilds.load(Ordering::Acquire), 1);
    assert_eq!(hits(&e, "content:alpha"), 1, "rebuilt from the files");
    e.destroy();
}
