//! Criterion benchmarks for Stage S1 (`fold`, `tokenize`, `query` parse, `score`)
//! over the exact same bench corpora as `engine/src/golden_dump.zig --bench`.

use std::hint::black_box;

use criterion::{Criterion, criterion_group};
use findit_core::query::Query;
use findit_core::score::{self, Haystack, Scratch};
use findit_core::text::{fold, tokenize};

const FIXED_NOW_NS: i64 = 1_800_000_000 * 1_000_000_000;

const FOLD_CORPUS: &[&[u8]] = &[
    b"",
    b"AuthService.swift",
    b"Caf\xc3\xa9",
    "caf\u{e9}".as_bytes(),
    "cafe\u{301}".as_bytes(),
    "CAF\u{c9}".as_bytes(),
    "\u{c5}ngstr\u{f6}m".as_bytes(),
    "A\u{30a}ngstro\u{308}m".as_bytes(),
    "\u{e5}ngstr\u{f6}m".as_bytes(),
    "\u{304c}".as_bytes(),
    "\u{304b}\u{309b}".as_bytes(),
    "\u{304b}\u{3099}".as_bytes(),
    "\u{304b}".as_bytes(),
    "\u{304c}.txt".as_bytes(),
    "caf\u{e9} menu.txt".as_bytes(),
    "na\u{ef}ve".as_bytes(),
    "nai\u{308}ve".as_bytes(),
    "na\u{ef}ve.txt".as_bytes(),
    "nai\u{308}ve.txt".as_bytes(),
    "r\u{e9}sum\u{e9}".as_bytes(),
    "\u{dc}n\u{ef}code \u{d1}ame".as_bytes(),
    "\u{dc}n\u{ef}code \u{d1}ame.md".as_bytes(),
    "Stra\u{df}e".as_bytes(),
    "STRA\u{1e9e}E".as_bytes(),
    "Stra\u{df}e.txt".as_bytes(),
    "stra\u{df}e.TXT".as_bytes(),
    "\u{130}stanbul".as_bytes(),
    "\u{130}stanbul.txt".as_bytes(),
    "\u{149}".as_bytes(),
    "\u{fb01}".as_bytes(),
    "\u{fb02}".as_bytes(),
    "\u{ff21}".as_bytes(),
    "\u{b2}".as_bytes(),
    b"Plain.TXT",
    b"AbC",
    b"Hello, WORLD! 123",
    "caf\u{e9}x".as_bytes(),
    b"a\xffb",
    b"prefix\xfe\xffsuffix",
    b"\xc3",
    b"\xe2\x82",
    b"\xf0\x9f\x9a",
    "🚀 launch.png".as_bytes(),
];

const PATH_CORPUS: &[&str] = &[
    "",
    "___",
    ".../---",
    "   \t\n  ",
    "a",
    "Z",
    "9",
    "v2",
    "2v",
    "AuthService.swift",
    "ApplicationState.swift",
    "TokenManager.swift",
    "foo_bar-baz.qux",
    "v2Thing",
    "HTTPServer",
    "iOS15Beta",
    "README",
    "README.md",
    "a.b.c",
    "src/foo/bar.rs",
    "version_2_10_release",
    "__init__.py",
    "/usr/local/bin/",
    "caf\u{e9}_LATTE",
    "cafe\u{301}-menu.pdf",
    "\u{c5}ngstr\u{f6}m.md",
    "A\u{30a}ngstr\u{f6}m_decomp.txt",
    "\u{304c}.txt",
    "\u{304b}\u{3099}_decomp.txt",
    "na\u{ef}ve.txt",
    "r\u{e9}sum\u{e9}.pdf",
    "\u{dc}n\u{ef}code \u{d1}ame.md",
    "Stra\u{df}e.txt",
    "\u{130}stanbul.txt",
    "🚀 launch.png",
    "XMLHttpRequestV2Parser_final-2026.09.15.tar.gz",
    "some/deep/path/readme-notes-old.txt",
    "crates/findit-core/src/text/tokenize.rs",
    "t01_t02_t03_t04_t05_t06_t07_t08_t09_t10_t11_t12_t13_t14_t15_t16_t17_t18_t19_t20_t21_t22_t23_t24_t25_t26_t27_t28_t29_t30_t31_t32_t33_t34",
    "very_long_component_name_that_exercises_multiple_camelCaseTransitions_and_12345_digits_plus_UTF8_caf\u{e9}_Stra\u{df}e_end.swift",
];

const QUERY_CORPUS: &[&[u8]] = &[
    b"Foo !bar \"Draft x\" baz:qux",
    b"a1 b2 c3 d4 e5 f6 g7 h8 qqq",
    b"ext:Swift,.md size:>1mb dm:7d path:src/Foo in:@proj kind:dir !is:hidden",
    b"foo size:big ext: dm:2026-13",
    b"content:Foo content:\"two words\" !content:x bar content:",
    b"size:0",
    b"size:<10kb",
    b"size:1..5mb",
    b"size:1.5k..",
    b"size:1..x",
    b"size:",
    b"dm:2w",
    b"dm:2026-09",
    b"dm:2026-09-15",
    b"dm:>2026-01-01",
    b"dm:<2026-01-01",
    b"dm:>7d",
    b"dm:<7d",
    b"dm:2026-00-01",
    b"dm:2024-02-29",
    b"dm:2025-02-29",
    b"dm:soon",
    b"dm:today",
    b"dm:yesterday",
    b"dm:3000-01-01",
    b"dm:9223372036854775807d",
    b"dm:999999999999999d",
    b"dm:>3000-01-01",
    b"dm:<3000-01-01",
    b"dm:>2262-04-11",
    b"dm:<2262-04-11",
    b"sem:the contractor invoice ext:txt",
    b"sem:keep this !ext:png name:report",
    b"sem:\"the contractor ext:txt invoice\" ext:md",
    b"sem:invoice sort:mtime",
    b"type:image,video !type:doc kind:folder kind:link name:Report",
    b"type:audio,archive,app,web",
    b"type:nope",
    b"in:\"/Users/a/Project Space\" repo:\"Project Space\"",
    b"auth service",
    b"\"README.md\"",
    b"as",
    b"ext:swift",
    b"ext:swift,md",
    b"size:>1mb",
    b"size:<10kb",
    b"size:1..5mb",
    b"size:0",
    b"dm:today",
    b"dm:yesterday",
    b"dm:7d",
    b"dm:2w",
    b"dm:2026-09",
    b"dm:2026-09-15",
    b"dm:>2026-01-01",
    b"path:src/foo",
    b"in:@proj",
    b"in:~/Projects",
    b"in:@work",
    b"in:.",
    b"kind:file",
    b"kind:dir",
    b"kind:folder",
    b"kind:package",
    b"kind:link",
    b"kind:symlink",
    b"is:hidden",
    b"is:cloud",
    b"is:local",
    b"is:offline",
    b"is:recent",
    b"!ext:png",
    b"!node_modules",
    b"!\"draft\"",
    b"!ext:png !draft",
    b"report 1",
    b"a",
    b"name:report",
    b"name:\"my report\"",
    b"content:budget",
    b"content:\"exact phrase\"",
    b"repo:.",
    b"repo:findit",
    b"on:Backup-2TB",
    b"on:Archive",
    b"glob:*.swift",
    b"glob:src/**/test_*.rs",
    b"glob:src/**/*.swift",
    b"glob:src/*.rs",
    b"glob:*.js !glob:*.min.js",
    b"glob:readme.*",
    b"glob:*.md ext:md",
    b"invoice glob:*.md",
    b"glob:",
    b"glob:**/foo.rs",
    b"glob:/root/anchored.rs",
    b"glob:/",
    b"re:invoice-\\d+",
    b"pathre:core/.*\\.swift$",
    b"pathre:core/test_.*\\.swift$",
    b"re:(?i)invoice-\\d+",
    b"re:(?i)readme",
    b"re:readme",
    b"re:^tmp",
    b"ext:txt !re:^tmp",
    b"re:^test_ ext:rs",
    b"re:\"a b\"",
    b"ext:md re:(",
    b"re:[a-",
    b"re:*x",
    b"re:(a)\\1",
    b"re:(?=x)",
    b"pathre:",
    b"re:(a+)+$",
    b"tag:red",
    b"tag:RED",
    b"tag:red,invoice",
    b"tag:red,blue",
    b"tag:invoice",
    b"tag:red ext:md",
    b"ext:md !tag:red",
    b"!tag:red,invoice",
    b"tag:nosuchtag",
    b"tag:",
    b"sem:the contractor invoice",
    b"ext:txt dm:2026-03 sem:the contractor invoice",
    b"sem:contract from last march",
    b"ext:txt sem:bill for construction work in March",
    b"sem:aspect ratio 16:9 video sem:second ext:mp4",
    b"foo bar",
    b"BAR foo",
    b"src \"bar\"",
    b"foo",
    b"a foo",
    b"a1 b2 c3 d4 e5 f6 g7 h8",
    b"readme",
    b"size:>1kb",
    b"parser path:src/compiler",
    b"txt in:src",
    b"\"draft_v1\"",
    b"content:test file",
    b"file ext:",
    b"src bar",
    b"aaa v",
    b"aaa a",
    b"sem:hello there ext:txt",
    b"widget",
    b"Draft",
    b"Ghost",
    b"",
    b" ",
    b"!",
    b"!!",
    b"\"",
    b"\"\"",
    b"\"unterminated",
    b":",
    b"::",
    b"ext:",
    b"ext:,",
    b"ext:,,,",
    b"size:>",
    b"size:..",
    b"size:1..",
    b"size:..5mb",
    b"size:99999999999999999999999999999999gb",
    b"dm:",
    b"dm:2026-13-45",
    b"dm:>",
    b"dm:99999999999999999999d",
    b"path:",
    b"in:",
    b"in:@",
    b"in:@nope",
    b"kind:",
    b"kind:nope",
    b"is:",
    b"is:nope",
    b"content:",
    b"content:\"",
    b"repo:",
    b"on:",
    b"!ext:",
    b"!\"\"",
    b"a b c d e f g h i j k l m n o p",
    b"\xff\xfe\xfd",
    b"\xc3",
    b"\xe2\x82",
    b"\xf0\x9f\x9a",
    b"\x00\x00\x00",
    b"ext:\x00",
    b"!:!:!:!:!:!:!:!:!:",
    b"\"\"\"\"\"\"\"\"\"\"",
    b"ext:txt ext:md ext:png ext:zig ext:o ext:log ext:bin ext:swift ext:x",
    b"ext:a,b,c,d,e,f,g,h,i",
    b"ext:a ext:b ext:c ext:d ext:e ext:f ext:g ext:h ext:i ext:j ext:k ext:l ext:m ext:n ext:o ext:p ext:q",
];

const SCORE_CANDIDATES: &[&str] = &[
    "/tmp/root/foo",
    "/tmp/root/foo.txt",
    "/tmp/root/FooBar.swift",
    "/tmp/root/foo_bar.c",
    "/tmp/root/bar/foo.txt",
    "/tmp/root/src/foo/bar.rs",
    "/tmp/root/other/bar.rs",
    "/tmp/root/README.md",
    "/tmp/root/some/deep/path/readme-notes-old.txt",
    "/tmp/root/AuthService.swift",
    "/tmp/root/ApplicationState.swift",
    "/tmp/root/src/TokenManager.swift",
    "/tmp/root/class.txt",
    "/tmp/root/draft-notes.md",
    "/tmp/root/drift.md",
    "/tmp/root/notes/draft.txt",
    "/tmp/root/caf\u{e9} menu.txt",
    "/tmp/root/\u{304c}.txt",
    "/tmp/root/na\u{ef}ve.txt",
    "/tmp/root/nai\u{308}ve.txt",
    "/tmp/root/Stra\u{df}e.txt",
    "/tmp/root/\u{c5}ngstr\u{f6}m.md",
    "/tmp/root/\u{130}stanbul.txt",
    "/tmp/root/Widget.swift",
    "/tmp/root/widget-extra-notes.swift",
    "/a/very/long/path/that/has/f/zzzz.txt",
];

const SCORE_QUERIES: &[&str] = &[
    "foo",
    "foo bar",
    "BAR foo",
    "src bar",
    "src \"bar\"",
    "readme",
    "as",
    "tm",
    "ass",
    "auth service",
    "\"draft\"",
    "!\"draft\" md",
    "tx",
    "cafe",
    "caf\u{e9}",
    "naive",
    "na\u{ef}ve",
    "strasse",
    "angstrom",
    "istanbul",
    "\u{304b}",
    "widget",
    "f",
];
fn bench_fold(c: &mut Criterion) {
    let mut dst = [0u8; 256];
    c.bench_function("fold_corpus", |b| {
        b.iter(|| {
            for &inp in FOLD_CORPUS {
                let res = fold::fold(&mut dst, black_box(inp));
                black_box(res);
            }
        });
    });
}

fn bench_tokenize(c: &mut Criterion) {
    let mut fbuf = [0u8; 512];
    c.bench_function("tokenize_corpus", |b| {
        b.iter(|| {
            for &inp in PATH_CORPUS {
                let mut it = tokenize::TokenIter::init(black_box(inp.as_bytes()));
                while let Some(tok) = it.next_token() {
                    let f = fold::fold(&mut fbuf, tok);
                    black_box(f);
                }
            }
        });
    });
}

fn bench_query_parse(c: &mut Criterion) {
    c.bench_function("query_corpus", |b| {
        b.iter(|| {
            for &qstr in QUERY_CORPUS {
                let mut q = Query::default();
                q.parse(black_box(qstr), FIXED_NOW_NS, &mut || 0);
                black_box(&q);
            }
        });
    });
    c.bench_function("query_no_dm_corpus", |b| {
        b.iter(|| {
            for &qstr in QUERY_CORPUS {
                if qstr.windows(3).any(|w| w == b"dm:") {
                    continue;
                }
                let mut q = Query::default();
                q.parse(black_box(qstr), FIXED_NOW_NS, &mut || 0);
                black_box(&q);
            }
        });
    });
}

fn bench_score(c: &mut Criterion) {
    let pre_hays: Vec<Haystack> = SCORE_CANDIDATES
        .iter()
        .map(|cand| {
            let mut h = Haystack::default();
            h.build_from_path(cand.as_bytes());
            h
        })
        .collect();
    let pre_queries: Vec<Query> = SCORE_QUERIES
        .iter()
        .map(|qstr| {
            let mut q = Query::default();
            q.parse(qstr.as_bytes(), FIXED_NOW_NS, &mut || 0);
            q
        })
        .collect();
    let mut scratch = Scratch::default();

    c.bench_function("score_corpus", |b| {
        b.iter(|| {
            for pq in &pre_queries {
                let needle = pq.needle();
                for ph in &pre_hays {
                    let sc =
                        score::smith_waterman(&mut scratch, black_box(needle), black_box(ph.hay()));
                    black_box(sc);
                }
            }
        });
    });
}

fn print_median_p95() {
    use std::time::Instant;
    const SAMPLES: usize = 200;
    let mut samples = [0u64; SAMPLES];

    // 1. Fold
    for s in &mut samples {
        let t0 = Instant::now();
        let mut dst = [0u8; 256];
        for _ in 0..100 {
            for &inp in FOLD_CORPUS {
                let res = fold::fold(&mut dst, black_box(inp));
                black_box(res);
            }
        }
        *s = (t0.elapsed().as_nanos() as u64) / 100;
    }
    samples.sort_unstable();
    let fold_med = samples[SAMPLES / 2];
    let fold_p95 = samples[(SAMPLES * 95) / 100];

    // 2. Tokenize
    for s in &mut samples {
        let t0 = Instant::now();
        let mut fbuf = [0u8; 512];
        for _ in 0..100 {
            for &inp in PATH_CORPUS {
                let mut it = tokenize::TokenIter::init(black_box(inp.as_bytes()));
                while let Some(tok) = it.next_token() {
                    let f = fold::fold(&mut fbuf, tok);
                    black_box(f);
                }
            }
        }
        *s = (t0.elapsed().as_nanos() as u64) / 100;
    }
    samples.sort_unstable();
    let tok_med = samples[SAMPLES / 2];
    let tok_p95 = samples[(SAMPLES * 95) / 100];

    // 3. Query
    // 3. Query (all) & Query (no dm:, like-for-like without localtime_r)
    for s in &mut samples {
        let t0 = Instant::now();
        for _ in 0..20 {
            for &qstr in QUERY_CORPUS {
                let mut q = Query::default();
                q.parse(black_box(qstr), FIXED_NOW_NS, &mut || 0);
                black_box(&q);
            }
        }
        *s = (t0.elapsed().as_nanos() as u64) / 20;
    }
    samples.sort_unstable();
    let query_med = samples[SAMPLES / 2];
    let query_p95 = samples[(SAMPLES * 95) / 100];

    for s in &mut samples {
        let t0 = Instant::now();
        for _ in 0..20 {
            for &qstr in QUERY_CORPUS {
                if qstr.windows(3).any(|w| w == b"dm:") {
                    continue;
                }
                let mut q = Query::default();
                q.parse(black_box(qstr), FIXED_NOW_NS, &mut || 0);
                black_box(&q);
            }
        }
        *s = (t0.elapsed().as_nanos() as u64) / 20;
    }
    samples.sort_unstable();
    let query_no_dm_med = samples[SAMPLES / 2];
    let query_no_dm_p95 = samples[(SAMPLES * 95) / 100];
    // 4. Score
    let pre_hays: Vec<Haystack> = SCORE_CANDIDATES
        .iter()
        .map(|cand| {
            let mut h = Haystack::default();
            h.build_from_path(cand.as_bytes());
            h
        })
        .collect();
    let pre_queries: Vec<Query> = SCORE_QUERIES
        .iter()
        .map(|qstr| {
            let mut q = Query::default();
            q.parse(qstr.as_bytes(), FIXED_NOW_NS, &mut || 0);
            q
        })
        .collect();
    for s in &mut samples {
        let t0 = Instant::now();
        let mut scratch = Scratch::default();
        for _ in 0..5 {
            for pq in &pre_queries {
                let needle = pq.needle();
                for ph in &pre_hays {
                    let sc =
                        score::smith_waterman(&mut scratch, black_box(needle), black_box(ph.hay()));
                    black_box(sc);
                }
            }
        }
        *s = (t0.elapsed().as_nanos() as u64) / 5;
    }
    samples.sort_unstable();
    let score_med = samples[SAMPLES / 2];
    let score_p95 = samples[(SAMPLES * 95) / 100];

    println!("--- RUST MICRO-BENCH SUMMARY (200 samples) ---");
    println!("fold_corpus_ns: median={fold_med}, p95={fold_p95}");
    println!("tokenize_corpus_ns: median={tok_med}, p95={tok_p95}");
    println!("query_corpus_ns: median={query_med}, p95={query_p95}");
    println!("query_no_dm_corpus_ns: median={query_no_dm_med}, p95={query_no_dm_p95}");
    println!("score_corpus_ns: median={score_med}, p95={score_p95}");
}

criterion_group!(
    benches,
    bench_fold,
    bench_tokenize,
    bench_query_parse,
    bench_score
);

fn main() {
    benches();
    print_median_p95();
    Criterion::default().configure_from_args().final_summary();
}
