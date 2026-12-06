//! Port of `engine/tests/fuzz_query_test.zig` + `proptest` property suites
//! required by Stage S1:
//! - fold is idempotent (`fold(fold(x)) == fold(x)`)
//! - tokenize never panics on arbitrary UTF-8 or invalid bytes
//! - query parser never panics and returns `filter_error <= query.len()`
//! - varint round-trips (single values and sorted posting lists)

use findit_core::query::Query;
use findit_core::score::{self, Haystack, MatchOut, Scratch};
use findit_core::text::{fold, tokenize};
use findit_core::varint;
use proptest::prelude::*;

const ITERATIONS: usize = 20_000;
const MAX_LEN: usize = 300;
const FIXED_NOW_NS: i64 = 1_800_000_000 * 1_000_000_000;

const FRAGMENTS: &[&[u8]] = &[
    b"ext:",
    b"size:",
    b"dm:",
    b"path:",
    b"in:",
    b"kind:",
    b"is:",
    b"content:",
    b"repo:",
    b"on:",
    b"!",
    b"\"",
    b":",
    b" ",
    b"..",
    b">",
    b"<",
    b"@",
    b"~/",
    b".",
    b",",
    b"*",
    b"today",
    b"yesterday",
    b"7d",
    b"2w",
    b"2026-09",
    b"2026-09-15",
    b"1mb",
    b"10kb",
    b"1..5mb",
    b"0",
    b"file",
    b"dir",
    b"package",
    b"hidden",
    b"cloud",
    b"local",
    b"offline",
    b"recent",
    b"swift",
    b"md",
    b"txt",
    b"png",
    b"alpha",
    b"beta",
    b"gamma",
    b"auth",
    b"service",
    b"as",
    "café".as_bytes(),
    "Ångström".as_bytes(),
    "が".as_bytes(),
    "🚀".as_bytes(),
    b"\xff",
    b"\xc3",
    b"\xe2\x82",
    b"\xf0\x9f",
    b"\x00",
    b"!!",
    b"\"\"",
    b"::",
    b"@proj",
    b"in:.",
    b"repo:.",
    b"!ext:png",
    b"\"draft\"",
];

struct SimpleRng(u64);

impl SimpleRng {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1);
        self.0
    }

    fn less_than(&mut self, max: usize) -> usize {
        (self.next_u64() as usize) % max
    }
}

fn gen_query<'a>(rng: &mut SimpleRng, buf: &'a mut [u8; MAX_LEN]) -> &'a [u8] {
    let target = rng.less_than(MAX_LEN + 1);
    let mut n = 0;
    while n < target {
        let roll = rng.less_than(100);
        if roll < 40 {
            let f = FRAGMENTS[rng.less_than(FRAGMENTS.len())];
            let take = f.len().min(target - n);
            buf[n..n + take].copy_from_slice(&f[..take]);
            n += take;
        } else if roll < 60 {
            buf[n] = match rng.less_than(6) {
                0 => b':',
                1 => b'!',
                2 => b'"',
                3 => b' ',
                4 => 0x80 + (rng.less_than(0x80) as u8),
                _ => 0xc0 + (rng.less_than(0x40) as u8),
            };
            n += 1;
        } else if roll < 72 {
            buf[n] = rng.less_than(256) as u8;
            n += 1;
        } else {
            buf[n] = 0x20 + (rng.less_than(0x5f) as u8);
            n += 1;
        }
    }
    &buf[..n]
}

const FIXTURE_FILES: &[&str] = &[
    "/fx/AuthService.swift",
    "/fx/auth/AuthToken.swift",
    "/fx/auth/README.md",
    "/fx/docs/draft notes.md",
    "/fx/docs/final.md",
    "/fx/docs/café menu.txt",
    "/fx/docs/Ångström.txt",
    "/fx/img/photo.png",
    "/fx/img/🚀 launch.png",
    "/fx/src/alpha.zig",
    "/fx/src/beta.zig",
    "/fx/src/gamma.zig",
    "/fx/src/deep/nested/dir/a",
    "/fx/build/output.log",
    "/fx/build/x.o",
    "/fx/.hidden/secret.txt",
    "/fx/big.bin",
    "/fx/が.txt",
    "/fx/weird:name.txt",
    "/fx/bang!name.md",
    "/fx/quote\"name.txt",
];

#[test]
fn fuzz_20k_random_queries_keep_every_invariant() {
    let mut rng = SimpleRng(0x5eed_f1d1_7e57_0001);
    let mut buf = [0u8; MAX_LEN];
    let mut scratch = Scratch::default();
    let mut m = MatchOut::default();

    let pre_hays: Vec<(&[u8], &[u8], Haystack)> = FIXTURE_FILES
        .iter()
        .map(|&p| {
            let mut h = Haystack::default();
            h.build_from_path(p.as_bytes());
            (p.as_bytes(), score::path_basename(p.as_bytes()), h)
        })
        .collect();

    let mut total_hits = 0u64;
    let mut nonempty = 0usize;

    for _ in 0..ITERATIONS {
        let q_bytes = gen_query(&mut rng, &mut buf);
        let mut q = Query::default();
        q.parse(q_bytes, FIXED_NOW_NS, &mut || 0);

        assert!((q.filter_error as usize) <= q_bytes.len());
        if q_bytes.is_empty() {
            assert_eq!(0, q.filter_error);
        }
        assert!(q.n <= 8);

        if q.n > 0 {
            let mut q_hits = 0;
            for (p_bytes, base_raw, hay) in &pre_hays {
                if !score::match_atoms(hay, base_raw, &q, &mut m) {
                    continue;
                }
                let sw = score::smith_waterman(&mut scratch, q.needle(), hay.hay());
                assert!(sw >= 0);
                let base_len = base_raw.len() as u32;
                let path_len = p_bytes.len() as u32;
                q_hits += 1;
                if q.n < 32 {
                    assert_eq!(0, m.mask >> q.n);
                }
                for s in &m.spans {
                    assert!(s.atom < 8);
                    assert!(s.field <= 2);
                    if s.field == 0 {
                        assert!(u32::from(s.start) + u32::from(s.len) <= base_len);
                    }
                    if s.field == 2 {
                        assert!(u32::from(s.start) + u32::from(s.len) <= path_len);
                    }
                }
            }
            total_hits += q_hits;
            if q_hits > 0 {
                nonempty += 1;
            }
        }
    }
    assert!(nonempty >= 50);
    assert!(total_hits > 0);
}

#[test]
fn fuzz_spans_on_non_ascii_basenames_are_raw_byte_ranges() {
    let files = [
        "/fx/が.txt",
        "/fx/café menu.txt",
        "/fx/Ångström.txt",
        "/fx/plain.txt",
    ];
    let mut q = Query::default();
    q.parse(b"tx", FIXED_NOW_NS, &mut || 0);

    let mut scratch = Scratch::default();
    let mut hay = Haystack::default();
    let mut m = MatchOut::default();

    let mut ascii_spans = 0;
    for &path in &files {
        let p_bytes = path.as_bytes();
        let name = score::path_basename(p_bytes);
        let res = score::score_candidate(
            &mut scratch,
            &mut hay,
            &mut m,
            &q,
            p_bytes,
            FIXED_NOW_NS,
            FIXED_NOW_NS,
        );
        assert!(res.matched);
        for s in &res.spans {
            if s.field != 0 {
                continue;
            }
            let end = (s.start + s.len) as usize;
            assert!(end <= name.len());
            assert_eq!(b"tx", &name[s.start as usize..end]);
            if name == b"plain.txt" {
                ascii_spans += 1;
            }
        }
    }
    assert_eq!(1, ascii_spans);
}

#[test]
fn fuzz_hand_picked_adversarial_queries() {
    let cases: &[&[u8]] = &[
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
        b"size:",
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
    ];
    for &q_bytes in cases {
        let mut q = Query::default();
        q.parse(q_bytes, FIXED_NOW_NS, &mut || 0);
        assert!((q.filter_error as usize) <= q_bytes.len());
        assert!(q.n <= 8);
    }

    for b in [b' ', b'"', b':', b'!', 0xff, 0x00, b'a'] {
        let big = [b; MAX_LEN];
        let mut q = Query::default();
        q.parse(&big, FIXED_NOW_NS, &mut || 0);
        assert!((q.filter_error as usize) <= big.len());
        assert!(q.n <= 8);
    }
}

// ---------------------------------------------------------------------------
// Proptest property suites (Stage S1 requirement)

proptest! {
    #[test]
    fn prop_fold_is_idempotent_utf8(s in ".*") {
        let src = s.as_bytes();
        let mut dst1 = vec![0u8; (src.len() * 4).max(16)];
        let f1 = fold::fold(&mut dst1, src).to_vec();
        let mut dst2 = vec![0u8; (f1.len() * 4).max(16)];
        let f2 = fold::fold(&mut dst2, &f1).to_vec();
        prop_assert_eq!(f1, f2);
    }

    #[test]
    fn prop_fold_is_idempotent_arbitrary_bytes(bytes in proptest::collection::vec(any::<u8>(), 0..256)) {
        let mut dst1 = vec![0u8; (bytes.len() * 4).max(16)];
        let f1 = fold::fold(&mut dst1, &bytes).to_vec();
        let mut dst2 = vec![0u8; (f1.len() * 4).max(16)];
        let f2 = fold::fold(&mut dst2, &f1).to_vec();
        prop_assert_eq!(f1, f2);
    }

    #[test]
    fn prop_tokenize_never_panics_utf8(s in ".*") {
        let toks = tokenize::tokenize(s.as_bytes());
        let (tri, bi) = tokenize::own_keys(s.as_bytes());
        let _ = (toks.len(), tri.len(), bi.len());
    }

    #[test]
    fn prop_tokenize_never_panics_arbitrary_bytes(bytes in proptest::collection::vec(any::<u8>(), 0..512)) {
        let toks = tokenize::tokenize(&bytes);
        let _ = tokenize::own_keys(&bytes);
        let _ = toks.len();
    }

    #[test]
    fn prop_query_parser_never_panics_and_bounds_filter_error(bytes in proptest::collection::vec(any::<u8>(), 0..512)) {
        let mut q = Query::default();
        q.parse(&bytes, FIXED_NOW_NS, &mut || 0);
        prop_assert!((q.filter_error as usize) <= bytes.len());
        if bytes.is_empty() {
            prop_assert_eq!(0, q.filter_error);
        }
        prop_assert!(q.n <= 8);
        prop_assert!(q.n_neg <= 8);
        prop_assert!(q.n_filters <= 16);
    }

    #[test]
    fn prop_varint_single_round_trips(val in any::<u32>()) {
        let mut buf = [0u8; 8];
        let n = varint::encode(&mut buf, val);
        prop_assert_eq!(varint::encoded_len(val), n);
        let dec = varint::decode(&buf[..n]).unwrap();
        prop_assert_eq!(val, dec.value);
        prop_assert_eq!(n, dec.len);
    }

    #[test]
    fn prop_varint_posting_list_round_trips(mut ids in proptest::collection::vec(1u32..10_000_000u32, 0..128)) {
        ids.sort_unstable();
        ids.dedup();
        let len = varint::list_encoded_len(&ids);
        let mut buf = vec![0u8; len];
        let written = varint::encode_list(&mut buf, &ids);
        prop_assert_eq!(len, written);
        prop_assert_eq!(ids.len() as u32, varint::list_count(&buf).unwrap());
        let mut out = vec![0u32; ids.len()];
        let decoded = varint::decode_list(&buf, &mut out).unwrap();
        prop_assert_eq!(ids.as_slice(), decoded);
        if let Some(&first) = ids.first() {
            prop_assert!(varint::contains_sorted_encoded(&buf, first));
        }
    }
}
