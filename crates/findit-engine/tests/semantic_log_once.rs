//! A missing embedder is diagnosed once per engine, not once per query.
use findit_engine::{Engine, Options, log};
use findit_store::semantic;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

#[test]
fn missing_embedder_logs_once_per_engine_across_100_queries() {
    semantic::set_embedder(None);
    let notices = Arc::new(AtomicUsize::new(0));
    let sink_count = notices.clone();
    log::set_sink(Some(Box::new(move |_, line| {
        if line.contains("no embedder registered") {
            sink_count.fetch_add(1, Ordering::Relaxed);
        }
    })));
    let mut cumulative = Vec::new();
    for _ in 0..2 {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let root = base.join("fixture");
        std::fs::create_dir(&root).unwrap();
        let mut options = Options::new(vec![root.as_os_str().as_encoded_bytes().to_vec()]);
        options.app_support_dir =
            Some(base.join("support").as_os_str().as_encoded_bytes().to_vec());
        options.persist = true;
        options.external_content = true;
        options.index_content = true;
        options.index_semantic = true;
        options.index_tags = false;
        let engine = Engine::create(options).unwrap();
        engine.wait_idle();
        for _ in 0..100 {
            engine.query(b"fixture");
        }
        engine.destroy();
        cumulative.push(notices.load(Ordering::Relaxed));
    }
    log::set_sink(None);
    println!("missing_embedder cumulative_notice_counts={cumulative:?}");
    assert_eq!(cumulative, [1, 2]);
}
