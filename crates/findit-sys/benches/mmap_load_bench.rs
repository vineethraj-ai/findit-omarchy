//! CP2 review M2: time the production loader (`findit_sys::mmap::load`: streaming
//! checksum via `read()`, then `mmap`) against Zig `snapshot.load`
//! (`golden-dump --bench-s2 --dirs N`). `FINDIT_BENCH_DIRS` (default 1000 → 100k
//! records; 5600 → 560k records) selects the synthetic index size.

use std::hint::black_box;
use std::time::Instant;

use criterion::{Criterion, criterion_group};
use findit_core::index::{Index, Kind};
use findit_core::snapshot;
use findit_sys::mmap;

const FILES_PER_DIR: u32 = 100;
const LOAD_SAMPLES: usize = 100;

fn dirs() -> u32 {
    std::env::var("FINDIT_BENCH_DIRS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1000)
}

fn build_index(dirs: u32) -> Index {
    let mut idx = Index::new();
    let root = idx.add_record(0, b"/bench/root", Kind::Dir, 0, 0, 0);
    for d in 0..dirs {
        let dname = format!("project_module_{d}");
        let did = idx.add_record(root, dname.as_bytes(), Kind::Dir, 0, 0, 0);
        idx.clear_scratch();
        idx.emit_own_keys(dname.as_bytes());
        idx.flush_scratch(did);
        for f in 0..FILES_PER_DIR {
            let fname = format!("ServiceHandler_{d}_{f}.swift");
            let fid = idx.add_record(
                did,
                fname.as_bytes(),
                Kind::File,
                0,
                1024,
                i64::from(d * 100 + f),
            );
            idx.clear_scratch();
            idx.emit_own_keys(fname.as_bytes());
            idx.emit_token_keys(dname.as_bytes());
            idx.flush_scratch(fid);
        }
    }
    idx
}

fn median_p95(mut samples: Vec<u64>) -> (u64, u64) {
    samples.sort_unstable();
    let n = samples.len();
    (samples[n / 2], samples[(n * 95) / 100])
}

fn print_median_p95() {
    let n_dirs = dirs();
    let idx = build_index(n_dirs);
    let tmp = tempfile::tempdir().unwrap();
    let t0 = Instant::now();
    let bytes =
        snapshot::write_stream(tmp.path(), snapshot::TMP_NAME, &idx, 1, b"cursor", b"", b"")
            .unwrap();
    snapshot::commit_tmp(tmp.path()).unwrap();
    let serialize_ns = t0.elapsed().as_nanos() as u64;

    let mut samples = Vec::with_capacity(LOAD_SAMPLES);
    for _ in 0..LOAD_SAMPLES {
        let t0 = Instant::now();
        let loaded = mmap::load(tmp.path()).unwrap();
        black_box(loaded.view.count());
        samples.push(t0.elapsed().as_nanos() as u64);
        drop(loaded);
    }
    let (load_med, load_p95) = median_p95(samples);
    println!(
        r#"{{
  "records": {},
  "snapshot_bytes": {},
  "serialize_stream_ns": {},
  "mmap_load_ns": {{"median": {}, "p95": {}}}
}}"#,
        idx.count(),
        bytes,
        serialize_ns,
        load_med,
        load_p95
    );
}

fn bench_mmap_load(c: &mut Criterion) {
    let idx = build_index(dirs());
    let tmp = tempfile::tempdir().unwrap();
    snapshot::write_stream(tmp.path(), snapshot::TMP_NAME, &idx, 1, b"cursor", b"", b"").unwrap();
    snapshot::commit_tmp(tmp.path()).unwrap();
    c.bench_function("mmap_load", |b| {
        b.iter(|| {
            let loaded = mmap::load(black_box(tmp.path())).unwrap();
            black_box(loaded.view.count());
        });
    });
}

criterion_group!(benches, bench_mmap_load);

fn main() {
    print_median_p95();
    benches();
    Criterion::default().configure_from_args().final_summary();
}
