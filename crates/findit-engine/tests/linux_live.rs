//! Live inotify updates on a temporary root. Does not index the user's home.
#![cfg(target_os = "linux")]

use std::os::unix::ffi::OsStrExt;
use std::time::{Duration, Instant};

use findit_engine::{Engine, Options};

fn has_name(engine: &Engine, query: &str, name: &str) -> bool {
    let result = engine.query(query.as_bytes());
    (0..result.items.len()).any(|i| result.basename(i) == name.as_bytes())
}

fn size_of(engine: &Engine, query: &str, name: &str) -> Option<u64> {
    let result = engine.query(query.as_bytes());
    (0..result.items.len())
        .find(|i| result.basename(*i) == name.as_bytes())
        .map(|i| result.items[i].size)
}

fn until(deadline: Instant, mut ready: impl FnMut() -> bool) -> bool {
    while Instant::now() < deadline {
        if ready() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    ready()
}

#[test]
fn live_create_rename_modify_delete_is_searchable_within_two_seconds() {
    let root = tempfile::tempdir().unwrap();
    let root_path = root.path().canonicalize().unwrap();
    let root_bytes = root_path.as_os_str().as_bytes().to_vec();
    let engine = Engine::create(Options {
        roots: vec![root_bytes.clone()],
        index_tags: false,
        index_content: false,
        index_semantic: false,
        ..Options::default()
    })
    .unwrap();
    engine.wait_idle();
    assert_eq!(engine.roots(), vec![root_bytes]);
    assert!(
        engine.watcher.is_watching(),
        "inotify watcher did not start"
    );

    let created = root_path.join("live-alpha.txt");
    std::fs::write(&created, b"one").unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    assert!(
        until(deadline, || has_name(
            &engine,
            "live-alpha",
            "live-alpha.txt"
        )),
        "create was not searchable within 2s"
    );

    let renamed = root_path.join("live-beta.txt");
    std::fs::rename(&created, &renamed).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    assert!(
        until(deadline, || {
            has_name(&engine, "live-beta", "live-beta.txt")
                && !has_name(&engine, "live-alpha", "live-alpha.txt")
        }),
        "rename was not searchable within 2s"
    );

    std::fs::write(&renamed, b"two-two").unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    assert!(
        until(deadline, || size_of(&engine, "live-beta", "live-beta.txt")
            == Some(7)),
        "modify was not searchable within 2s"
    );

    std::fs::remove_file(&renamed).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    assert!(
        until(deadline, || !has_name(
            &engine,
            "live-beta",
            "live-beta.txt"
        )),
        "delete was not searchable within 2s"
    );
    engine.destroy();
}
