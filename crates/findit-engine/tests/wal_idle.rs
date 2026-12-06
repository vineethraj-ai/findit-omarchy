use findit_engine::{Engine, Options};
use std::sync::atomic::Ordering;

#[test]
fn content_worker_truncates_wal_before_publishing_idle() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let root = base.join("fixture");
    std::fs::create_dir(&root).unwrap();
    let body = b"quartz needle body ".repeat(32_000);
    for i in 0..4 {
        std::fs::write(root.join(format!("body-{i}.txt")), &body).unwrap();
    }
    let support = base.join("support");
    let mut options = Options::new(vec![root.as_os_str().as_encoded_bytes().to_vec()]);
    options.app_support_dir = Some(support.as_os_str().as_encoded_bytes().to_vec());
    options.persist = true;
    options.index_content = true;
    options.index_tags = false;
    let engine = Engine::create(options).unwrap();
    engine.wait_idle();
    let indexed = engine
        .shared
        .lock()
        .unwrap()
        .content
        .as_ref()
        .unwrap()
        .bytes_indexed
        .load(Ordering::Acquire);
    let wal = std::fs::metadata(support.join("index/content.sqlite-wal"))
        .unwrap()
        .len();
    engine.destroy();
    println!("groundwork_wal worker_bytes={indexed} worker_idle_wal={wal}");
    assert!(indexed >= (body.len() * 4) as u64);
    assert!(wal < 1024 * 1024);
}
