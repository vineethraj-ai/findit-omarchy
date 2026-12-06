//! Groundwork 1.1: filter-only scans must visit every live record slot.
use findit_core::index::Kind;
use findit_engine::{Engine, Options};
use std::sync::Arc;
use std::time::Instant;

struct Synthetic {
    engine: Arc<Engine>,
    _tmp: tempfile::TempDir,
}
impl Synthetic {
    fn new(slots: u32) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let path = root.as_os_str().as_encoded_bytes().to_vec();
        let engine = Engine::create(Options::new(vec![path.clone()])).unwrap();
        engine.wait_idle();
        engine.watcher.stop();
        {
            let mut sh = engine.shared.lock().unwrap();
            let parent = sh.index.lookup_path(&path).unwrap();
            while sh.index.count() < slots {
                let id = sh.index.count() + 1;
                let needle = id == 200_100 || id == 200_200;
                let name = if needle {
                    format!("needle-{id}.txt")
                } else {
                    format!("record-{id}.txt")
                };
                sh.index.add_record(
                    parent,
                    name.as_bytes(),
                    Kind::File,
                    0,
                    1,
                    if needle { 0 } else { 1 },
                );
            }
        }
        Self { engine, _tmp: tmp }
    }
}
impl Drop for Synthetic {
    fn drop(&mut self) {
        self.engine.destroy();
    }
}

#[test]
fn filter_only_scan_finds_matches_above_200000_without_filter_error() {
    let fixture = Synthetic::new(200_500);
    let result = fixture.engine.query(b"name:needle");
    assert_eq!(
        result.items.iter().map(|h| h.file_id).collect::<Vec<_>>(),
        [200_100, 200_200]
    );
    assert_eq!(result.filter_error, 0);
}

#[test]
fn filter_only_scan_reports_200k_500k_1m_timings() {
    for slots in [200_000, 500_000, 1_000_000] {
        let fixture = Synthetic::new(slots);
        let start = Instant::now();
        let result = fixture.engine.query(b"name:absentneedle");
        let elapsed = start.elapsed();
        println!("filter_scan slots={slots} wall_ns={}", elapsed.as_nanos());
        assert!(result.items.is_empty());
        assert_eq!(result.filter_error, 0);
    }
}
