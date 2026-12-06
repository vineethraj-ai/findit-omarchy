//! Criterion + like-for-like median/p95 dump for Stage S2 storage benches.
//! Matches `engine/src/golden_dump.zig --bench-s2`: 1000 dirs × 100 files.

use std::hint::black_box;
use std::time::Instant;

use criterion::{Criterion, criterion_group};
use findit_core::history::{self, History};
use findit_core::index::{Index, Kind, trigram_key};
use findit_core::snapshot;

const DIRS: u32 = 1000;
const FILES_PER_DIR: u32 = 100;
const SER_SAMPLES: usize = 25;
const LOAD_SAMPLES: usize = 100;
const POST_SAMPLES: usize = 200;
const HIST_SAMPLES: usize = 200;

fn build_index() -> Index {
    let mut idx = Index::new();
    let root = idx.add_record(0, b"/bench/root", Kind::Dir, 0, 0, 0);
    for d in 0..DIRS {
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
    let idx = build_index();
    let mut ser_samples = Vec::with_capacity(SER_SAMPLES);
    let mut snap = Vec::new();
    for i in 0..SER_SAMPLES {
        let t0 = Instant::now();
        let buf = snapshot::build(&idx, 1, b"cursor", b"", b"");
        ser_samples.push(t0.elapsed().as_nanos() as u64);
        if i == 0 {
            snap = buf;
        }
    }
    let (ser_med, ser_p95) = median_p95(ser_samples);

    let tmp = tempfile::tempdir().unwrap();
    snapshot::write_file(tmp.path(), &snap).unwrap();
    let path = tmp.path().join(snapshot::FILE_NAME);

    let mut load_samples = Vec::with_capacity(LOAD_SAMPLES);
    for _ in 0..LOAD_SAMPLES {
        let t0 = Instant::now();
        let file = std::fs::File::open(&path).unwrap();
        snapshot::verify_file_stream(&file).unwrap();
        let view = snapshot::parse_slice(&snap).unwrap();
        black_box(view.count());
        load_samples.push(t0.elapsed().as_nanos() as u64);
    }
    let (load_med, load_p95) = median_p95(load_samples);

    let view = snapshot::parse_slice(&snap).unwrap();
    let k_ser = trigram_key(b's', b'e', b'r');
    let k_han = trigram_key(b'h', b'a', b'n');
    let c1 = view.tri_count(k_ser) as usize;
    let c2 = view.tri_count(k_han) as usize;
    let mut out1 = vec![0u32; c1];
    let mut out2 = vec![0u32; c2];
    let mut inter = Vec::with_capacity(c1.min(c2));
    let mut post_samples = Vec::with_capacity(POST_SAMPLES);
    for _ in 0..POST_SAMPLES {
        let t0 = Instant::now();
        let l1 = view.tri_list_into(k_ser, &mut out1);
        let l2 = view.tri_list_into(k_han, &mut out2);
        inter.clear();
        let mut p1 = 0usize;
        let mut p2 = 0usize;
        while p1 < l1.len() && p2 < l2.len() {
            if l1[p1] == l2[p2] {
                inter.push(l1[p1]);
                p1 += 1;
                p2 += 1;
            } else if l1[p1] < l2[p2] {
                p1 += 1;
            } else {
                p2 += 1;
            }
        }
        black_box(&inter);
        post_samples.push(t0.elapsed().as_nanos() as u64);
    }
    let (post_med, post_p95) = median_p95(post_samples);

    let mut hist_samples = Vec::with_capacity(HIST_SAMPLES);
    for _ in 0..HIST_SAMPLES {
        let h = History::init(2048);
        let t0 = Instant::now();
        for step in 1u64..=200 {
            h.record_at(
                step * 3000,
                history::Kind::Rename,
                b"/r/a/Draft.md",
                b"/r/b/Final.md",
            );
        }
        let res = h.resolve(b"/r/a/Draft.md");
        black_box(res);
        hist_samples.push(t0.elapsed().as_nanos() as u64);
    }
    let (hist_med, hist_p95) = median_p95(hist_samples);

    println!(
        r#"{{
  "records": {},
  "snapshot_bytes": {},
  "serialize_ns": {{"median": {}, "p95": {}}},
  "load_verify_ns": {{"median": {}, "p95": {}}},
  "posting_decode_intersect_ns": {{"median": {}, "p95": {}}},
  "history_200_append_resolve_ns": {{"median": {}, "p95": {}}}
}}"#,
        idx.count(),
        snap.len(),
        ser_med,
        ser_p95,
        load_med,
        load_p95,
        post_med,
        post_p95,
        hist_med,
        hist_p95,
    );
}

fn bench_serialize(c: &mut Criterion) {
    let idx = build_index();
    c.bench_function("s2_serialize_100k", |b| {
        b.iter(|| {
            let buf = snapshot::build(&idx, 1, b"cursor", b"", b"");
            black_box(buf.len());
        });
    });
}

fn bench_load_verify(c: &mut Criterion) {
    let idx = build_index();
    let snap = snapshot::build(&idx, 1, b"cursor", b"", b"");
    c.bench_function("s2_parse_verify_100k", |b| {
        b.iter(|| {
            let v = snapshot::parse_slice(black_box(&snap)).unwrap();
            black_box(v.count());
        });
    });
}

fn bench_posting(c: &mut Criterion) {
    let idx = build_index();
    let snap = snapshot::build(&idx, 1, b"cursor", b"", b"");
    let view = snapshot::parse_slice(&snap).unwrap();
    let k_ser = trigram_key(b's', b'e', b'r');
    let k_han = trigram_key(b'h', b'a', b'n');
    let mut out1 = vec![0u32; view.tri_count(k_ser) as usize];
    let mut out2 = vec![0u32; view.tri_count(k_han) as usize];
    c.bench_function("s2_posting_decode_intersect", |b| {
        b.iter(|| {
            let l1 = view.tri_list_into(k_ser, &mut out1);
            let l2 = view.tri_list_into(k_han, &mut out2);
            let mut n = 0usize;
            let mut p1 = 0usize;
            let mut p2 = 0usize;
            while p1 < l1.len() && p2 < l2.len() {
                match l1[p1].cmp(&l2[p2]) {
                    std::cmp::Ordering::Equal => {
                        n += 1;
                        p1 += 1;
                        p2 += 1;
                    }
                    std::cmp::Ordering::Less => p1 += 1,
                    std::cmp::Ordering::Greater => p2 += 1,
                }
            }
            black_box(n);
        });
    });
}

fn bench_history(c: &mut Criterion) {
    c.bench_function("s2_history_200_append_resolve", |b| {
        b.iter(|| {
            let h = History::init(2048);
            for step in 1u64..=200 {
                h.record_at(
                    step * 3000,
                    history::Kind::Rename,
                    b"/r/a/Draft.md",
                    b"/r/b/Final.md",
                );
            }
            black_box(h.resolve(b"/r/a/Draft.md"));
        });
    });
}

criterion_group!(
    benches,
    bench_serialize,
    bench_load_verify,
    bench_posting,
    bench_history
);

fn main() {
    print_median_p95();
    benches();
    Criterion::default().configure_from_args().final_summary();
}
