//! Golden verification tests for `findit-core` against reference goldens
//! in `crates/findit-core/tests/golden/*.json`.

use std::path::PathBuf;

use findit_core::query::{self, FilterKind, Query};
use findit_core::score::{self, Haystack, MatchOut, Scratch, Span};
use findit_core::text::{fold, tokenize, unicode};
use findit_core::varint;
use serde::Deserialize;

fn golden_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden")
}

fn decode_hex(s: &str) -> Vec<u8> {
    assert_eq!(s.len() % 2, 0);
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

// ---------------------------------------------------------------------------
// 1. Varint goldens

#[derive(Deserialize)]
struct VarintGolden {
    single_values: Vec<SingleVarintCase>,
    posting_lists: Vec<PostingListCase>,
    malformed_single_hex: Vec<String>,
    malformed_lists_hex: Vec<String>,
}

#[derive(Deserialize)]
struct SingleVarintCase {
    value: u32,
    encoded_len: usize,
    bytes_hex: String,
}

#[derive(Deserialize)]
struct ContainsProbe {
    id: u32,
    present: bool,
}

#[derive(Deserialize)]
struct PostingListCase {
    ids: Vec<u32>,
    encoded_len: usize,
    bytes_hex: String,
    contains_probes: Vec<ContainsProbe>,
}

#[test]
fn golden_varint() {
    let raw = std::fs::read_to_string(golden_dir().join("varint.json")).unwrap();
    let g: VarintGolden = serde_json::from_str(&raw).unwrap();

    for sc in &g.single_values {
        assert_eq!(sc.encoded_len, varint::encoded_len(sc.value));
        let mut buf = [0u8; 8];
        let n = varint::encode(&mut buf, sc.value);
        assert_eq!(sc.encoded_len, n);
        assert_eq!(decode_hex(&sc.bytes_hex), &buf[..n]);
        let dec = varint::decode(&buf[..n]).unwrap();
        assert_eq!(sc.value, dec.value);
        assert_eq!(n, dec.len);
    }

    for pc in &g.posting_lists {
        assert_eq!(pc.encoded_len, varint::list_encoded_len(&pc.ids));
        let mut buf = vec![0u8; pc.encoded_len];
        let n = varint::encode_list(&mut buf, &pc.ids);
        assert_eq!(pc.encoded_len, n);
        assert_eq!(decode_hex(&pc.bytes_hex), buf);
        assert_eq!(pc.ids.len() as u32, varint::list_count(&buf).unwrap());
        let mut out = vec![0u32; pc.ids.len()];
        let back = varint::decode_list(&buf, &mut out).unwrap();
        assert_eq!(pc.ids.as_slice(), back);
        for probe in &pc.contains_probes {
            assert_eq!(
                probe.present,
                varint::contains_sorted_encoded(&buf, probe.id)
            );
        }
    }

    for hex in &g.malformed_single_hex {
        let bytes = decode_hex(hex);
        assert!(varint::decode(&bytes).is_err(), "expected err for {hex}");
    }

    for hex in &g.malformed_lists_hex {
        let bytes = decode_hex(hex);
        let mut out = [0u32; 16];
        assert!(
            varint::decode_list(&bytes, &mut out).is_err(),
            "expected list err for {hex}"
        );
    }
}

// ---------------------------------------------------------------------------
// 2. Unicode & Fold deterministic coverage

#[test]
fn golden_unicode_and_fold() {
    assert_eq!(unicode::FORMAT_VERSION, unicode::NFKD.version());
    const {
        assert!(unicode::NFKD.count > 1000);
        assert!(unicode::CASEFOLD.count > 1000);
    }

    let fi_seq = unicode::NFKD.lookup('ﬁ' as u32).expect("NFKD ligature fi");
    let fi_cps: Vec<u32> = (0..fi_seq.len as usize).map(|i| fi_seq.at(i)).collect();
    assert_eq!(fi_cps, vec!['f' as u32, 'i' as u32]);

    assert_eq!(unicode::fold_cp('A' as u32), 'a' as u32);
    assert_eq!(unicode::fold_cp('Ω' as u32), 'ω' as u32);
    assert_eq!(unicode::fold_cp('Д' as u32), 'д' as u32);
    assert!(unicode::is_mark(0x0301) && unicode::is_mark(0x3099));
    assert!(!unicode::is_mark('a' as u32) && !unicode::is_mark('漢' as u32));

    let fold_cases: &[(&str, &str, bool)] = &[
        ("AuthService.SWIFT", "authservice.swift", false),
        ("café.txt", "cafe.txt", true),
        ("cafe\u{0301}.txt", "cafe.txt", true),
        ("CAFÉ", "cafe", true),
        ("Ångström", "angstrom", true),
        ("A\u{030a}ngstro\u{308}m", "angstrom", true),
        ("Straße.txt", "strasse.txt", true),
        ("STRAẞE", "strasse", true),
        ("İstanbul", "istanbul", true),
        ("Ωmega_ДАННЫЕ", "ωmega_данные", true),
        ("ﬁle-Ａ²", "file-a2", true),
        ("が.txt", "か.txt", true),
        ("か\u{3099}.txt", "か.txt", true),
        ("東京レポート.pdf", "東京レホート.pdf", true),
        ("ｶﾀｶﾅ.txt", "カタカナ.txt", true),
        ("한글.txt", "\u{1112}\u{1161}\u{11ab}\u{1100}\u{1173}\u{11af}.txt", true),
        (
            "\u{1112}\u{1161}\u{11ab}\u{1100}\u{1173}\u{11af}.txt",
            "\u{1112}\u{1161}\u{11ab}\u{1100}\u{1173}\u{11af}.txt",
            true,
        ),
        ("🚀 launch 🎉.txt", "🚀 launch 🎉.txt", true),
        ("👨‍👩‍👧‍👦 family.md", "👨‍👩‍👧‍👦 family.md", true),
    ];

    let mut dst = [0u8; 256];
    let mut dst2 = [0u8; 256];
    let mut map = [0u16; 257];
    for &(input, expected, expect_mapped) in fold_cases {
        let got = fold::fold(&mut dst, input.as_bytes());
        assert_eq!(expected.as_bytes(), got, "fold mismatch for {input:?}");

        let mut mapped = false;
        let got_m = fold::fold_map(&mut dst2, input.as_bytes(), &mut map, &mut mapped);
        assert_eq!(expected.as_bytes(), got_m, "fold_map mismatch for {input:?}");
        assert_eq!(expect_mapped, mapped, "mapped mismatch for {input:?}");
    }

    // Raw range mapping across non-ASCII expansions and multi-byte sequences.
    let raw = "Straße_café_🚀.txt";
    let mut mapped = false;
    let fm_len = fold::fold_map(&mut dst2, raw.as_bytes(), &mut map, &mut mapped).len();
    assert!(mapped);
    assert_eq!(b"strasse_cafe_\xf0\x9f\x9a\x80.txt", &dst2[..fm_len]);
    assert_eq!(
        fold::Range { start: 0, len: "Straße".len() },
        fold::raw_range(&map, fm_len, mapped, 0, 7)
    );
    assert_eq!(
        fold::Range {
            start: "Straße_".len(),
            len: "café".len(),
        },
        fold::raw_range(&map, fm_len, mapped, 8, 4)
    );
    assert_eq!(
        fold::Range {
            start: "Straße_café_🚀.".len(),
            len: 3,
        },
        fold::raw_range(&map, fm_len, mapped, fm_len - 3, 3)
    );

    // Truncation on codepoint / expansion boundary sets sentinel to consumed raw bytes.
    let mut tiny = [0u8; 5];
    let mut tmap = [0u16; 6];
    let mut tmapped = false;
    let tfm = fold::fold_map(&mut tiny, "straß".as_bytes(), &mut tmap, &mut tmapped);
    assert_eq!(b"stra", tfm);
    assert!(tmapped);
    assert_eq!(4, tmap[tfm.len()]);
}

// ---------------------------------------------------------------------------
// 3. Tokenize goldens

#[derive(Deserialize)]
struct TokenizeGolden {
    cases: Vec<TokenizeCase>,
}

#[derive(Deserialize)]
struct TokenizeCase {
    input: String,
    raw_tokens: Vec<String>,
    folded_tokens: Vec<String>,
    initials_hex: String,
    initial_starts: Vec<u16>,
    acronym_keys: Vec<u32>,
    tri_keys: Vec<u32>,
    bi_keys: Vec<u16>,
}

#[test]
fn golden_tokenize() {
    let raw = std::fs::read_to_string(golden_dir().join("tokenize.json")).unwrap();
    let g: TokenizeGolden = serde_json::from_str(&raw).unwrap();

    for c in &g.cases {
        let inp = c.input.as_bytes();
        let raw_toks: Vec<String> = tokenize::TokenIter::init(inp)
            .map(|t| String::from_utf8(t.to_vec()).unwrap())
            .collect();
        assert_eq!(
            c.raw_tokens, raw_toks,
            "raw_tokens mismatch for {:?}",
            c.input
        );

        let folded_toks: Vec<String> = tokenize::tokenize(inp)
            .into_iter()
            .map(|t| String::from_utf8(t).unwrap())
            .collect();
        assert_eq!(
            c.folded_tokens, folded_toks,
            "folded_tokens mismatch for {:?}",
            c.input
        );

        let mut ini = [0u8; tokenize::MAX_INITIALS];
        let mut starts = [0u16; tokenize::MAX_INITIALS];
        let ini_slice = tokenize::initials(inp, &mut ini, &mut starts);
        assert_eq!(decode_hex(&c.initials_hex), ini_slice);
        assert_eq!(c.initial_starts.as_slice(), &starts[..ini_slice.len()]);

        let mut acr = Vec::new();
        tokenize::emit_acronym_keys(&mut acr, inp);
        assert_eq!(c.acronym_keys, acr);

        let (tri, bi) = tokenize::own_keys(inp);
        assert_eq!(c.tri_keys, tri, "tri_keys mismatch for {:?}", c.input);
        assert_eq!(c.bi_keys, bi, "bi_keys mismatch for {:?}", c.input);
    }
}

// ---------------------------------------------------------------------------
// 4. Query goldens

#[derive(Deserialize)]
struct QueryGolden {
    now_ns: i64,
    cases: Vec<QueryCase>,
    non_utc_gmtoff_s: i64,
    non_utc_cases: Vec<QueryCase>,
}

#[derive(Deserialize)]
struct AtomGolden {
    text_hex: String,
    raw_off: u32,
    exact: bool,
    acronym_ok: bool,
}

#[derive(Deserialize)]
struct QueryCase {
    raw_hex: String,
    filter_error: u32,
    error_term_hex: String,
    needle_hex: String,
    has_multi: bool,
    filters_only: bool,
    has_acronym: bool,
    atoms: Vec<AtomGolden>,
    neg: Vec<AtomGolden>,
    filters: Vec<serde_json::Value>,
}

fn check_query_case(idx: usize, c: &QueryCase, now_ns: i64, gmtoff_s: i64) {
    let q_bytes = decode_hex(&c.raw_hex);
    let mut q = Query::default();
    q.parse(&q_bytes, now_ns, &mut || gmtoff_s);

    assert_eq!(
        c.filter_error,
        q.filter_error,
        "case #{idx} ({:?} / hex {}) filter_error mismatch",
        String::from_utf8_lossy(&q_bytes),
        c.raw_hex
    );
    assert_eq!(
        decode_hex(&c.error_term_hex),
        query::error_term(&q_bytes, q.filter_error),
        "case #{idx} error_term mismatch"
    );
    assert_eq!(
        decode_hex(&c.needle_hex),
        q.needle(),
        "case #{idx} needle mismatch"
    );
    assert_eq!(c.has_multi, q.has_multi, "case #{idx} has_multi mismatch");
    assert_eq!(
        c.filters_only,
        q.filters_only(),
        "case #{idx} filters_only mismatch"
    );
    assert_eq!(
        c.has_acronym,
        q.has_acronym_atom(),
        "case #{idx} has_acronym mismatch"
    );

    assert_eq!(c.atoms.len(), q.n, "case #{idx} atom count mismatch");
    for (a_exp, a_got) in c.atoms.iter().zip(q.positive_iter()) {
        assert_eq!(decode_hex(&a_exp.text_hex), q.atom_text(a_got));
        assert_eq!(a_exp.raw_off, a_got.raw_off);
        assert_eq!(a_exp.exact, a_got.exact);
        assert_eq!(a_exp.acronym_ok, a_got.acronym_ok);
    }

    assert_eq!(c.neg.len(), q.n_neg, "case #{idx} neg count mismatch");
    for (a_exp, a_got) in c.neg.iter().zip(q.negated_iter()) {
        assert_eq!(decode_hex(&a_exp.text_hex), q.atom_text(a_got));
        assert_eq!(a_exp.raw_off, a_got.raw_off);
        assert_eq!(a_exp.exact, a_got.exact);
        assert_eq!(a_exp.acronym_ok, a_got.acronym_ok);
    }

    assert_eq!(
        c.filters.len(),
        q.n_filters,
        "case #{idx} filter count mismatch"
    );
    for (f_exp, f_got) in c.filters.iter().zip(q.filter_list()) {
        assert_eq!(f_exp["neg"].as_bool().unwrap(), f_got.neg);
        assert_eq!(f_exp["raw_off"].as_u64().unwrap() as u32, f_got.raw_off);
        let k_str = f_exp["kind"].as_str().unwrap();
        match (k_str, f_got.kind) {
            ("ext", FilterKind::Ext(ext)) => {
                let arr = f_exp["items_hex"].as_array().unwrap();
                assert_eq!(arr.len(), ext.n);
                for (e_hex, &s) in arr.iter().zip(&ext.items[..ext.n]) {
                    assert_eq!(decode_hex(e_hex.as_str().unwrap()), q.slice(s));
                }
            }
            ("size", FilterKind::Size(rg)) => {
                assert_eq!(f_exp["min"].as_i64(), rg.min, "case #{idx} size.min");
                assert_eq!(f_exp["max"].as_i64(), rg.max, "case #{idx} size.max");
            }
            ("dm", FilterKind::Dm(rg)) => {
                assert_eq!(f_exp["min"].as_i64(), rg.min, "case #{idx} dm.min");
                assert_eq!(f_exp["max"].as_i64(), rg.max, "case #{idx} dm.max");
            }
            ("path", FilterKind::Path(s)) => {
                assert_eq!(decode_hex(f_exp["val_hex"].as_str().unwrap()), q.slice(s));
            }
            ("in", FilterKind::In(s)) => {
                assert_eq!(decode_hex(f_exp["val_hex"].as_str().unwrap()), q.slice(s));
            }
            ("kind", FilterKind::Kind(kf)) => {
                assert_eq!(f_exp["val"].as_str().unwrap(), kf.as_str());
            }
            ("is", FilterKind::Is(isf)) => {
                assert_eq!(f_exp["val"].as_str().unwrap(), isf.as_str());
            }
            ("content", FilterKind::Content(ct)) => {
                assert_eq!(f_exp["phrase"].as_bool().unwrap(), ct.phrase);
                assert_eq!(
                    decode_hex(f_exp["text_hex"].as_str().unwrap()),
                    q.slice(ct.text)
                );
            }
            ("repo", FilterKind::Repo(s)) => {
                assert_eq!(decode_hex(f_exp["val_hex"].as_str().unwrap()), q.slice(s));
            }
            ("on", FilterKind::On(s)) => {
                assert_eq!(decode_hex(f_exp["val_hex"].as_str().unwrap()), q.slice(s));
            }
            ("glob", FilterKind::Glob(gt)) => {
                assert_eq!(f_exp["anchored"].as_bool().unwrap(), gt.anchored);
                assert_eq!(
                    decode_hex(f_exp["pattern_hex"].as_str().unwrap()),
                    q.slice(gt.pattern)
                );
            }
            ("re", FilterKind::Re(rt)) => {
                assert_eq!(f_exp["on_path"].as_bool().unwrap(), rt.on_path);
                assert_eq!(
                    decode_hex(f_exp["pattern_hex"].as_str().unwrap()),
                    q.slice(rt.pattern)
                );
            }
            ("tag", FilterKind::Tag(tl)) => {
                let arr = f_exp["items_hex"].as_array().unwrap();
                assert_eq!(arr.len(), tl.n);
                for (e_hex, &s) in arr.iter().zip(&tl.items[..tl.n]) {
                    assert_eq!(decode_hex(e_hex.as_str().unwrap()), q.slice(s));
                }
            }
            ("sem", FilterKind::Sem(s)) => {
                assert_eq!(decode_hex(f_exp["val_hex"].as_str().unwrap()), q.slice(s));
            }
            ("types", FilterKind::Types(bits)) => {
                assert_eq!(f_exp["bits"].as_u64().unwrap() as u8, bits);
            }
            ("name", FilterKind::Name(s)) => {
                assert_eq!(decode_hex(f_exp["val_hex"].as_str().unwrap()), q.slice(s));
            }
            ("sort", FilterKind::Sort(s)) => {
                assert_eq!(decode_hex(f_exp["val_hex"].as_str().unwrap()), q.slice(s));
            }
            other => panic!("unexpected filter mismatch in case #{idx}: {other:?}"),
        }
    }
}

#[test]
fn golden_query() {
    let raw = std::fs::read_to_string(golden_dir().join("query.json")).unwrap();
    let g: QueryGolden = serde_json::from_str(&raw).unwrap();

    for (idx, c) in g.cases.iter().enumerate() {
        check_query_case(idx, c, g.now_ns, 0);
    }
    assert!(!g.non_utc_cases.is_empty());
    assert_ne!(0, g.non_utc_gmtoff_s);
    for (idx, c) in g.non_utc_cases.iter().enumerate() {
        check_query_case(idx, c, g.now_ns, g.non_utc_gmtoff_s);
    }
}

// ---------------------------------------------------------------------------
// 5. Score goldens

#[derive(Deserialize)]
struct ScoreGolden {
    pairs: Vec<ScorePairCase>,
}

#[derive(Deserialize)]
struct SpanGolden {
    atom: u16,
    field: u16,
    start: u16,
    len: u16,
}

#[derive(Deserialize)]
struct ScorePairCase {
    query: String,
    path: String,
    hay_hex: String,
    sw_max: i32,
    raw_sw: i32,
    matched: bool,
    tier: u8,
    rank: u32,
    score: u16,
    mask: u32,
    acronym: bool,
    all_in_base: bool,
    spans: Vec<SpanGolden>,
}

#[test]
fn golden_score() {
    let raw = std::fs::read_to_string(golden_dir().join("score.json")).unwrap();
    let g: ScoreGolden = serde_json::from_str(&raw).unwrap();

    let fixed_now_ns: i64 = 1_800_000_000 * 1_000_000_000;
    let mtime_ns: i64 = fixed_now_ns - 3600 * 1_000_000_000;

    let mut scratch = Scratch::default();
    let mut hay = Haystack::default();
    let mut m = MatchOut::default();

    for (idx, p) in g.pairs.iter().enumerate() {
        let mut q = Query::default();
        q.parse(p.query.as_bytes(), fixed_now_ns, &mut || 0);

        let res = score::score_candidate(
            &mut scratch,
            &mut hay,
            &mut m,
            &q,
            p.path.as_bytes(),
            mtime_ns,
            fixed_now_ns,
        );

        assert_eq!(
            decode_hex(&p.hay_hex),
            hay.hay(),
            "pair #{idx} ({:?}, {:?}) hay mismatch",
            p.query,
            p.path
        );
        assert_eq!(p.sw_max, res.sw_max, "pair #{idx} sw_max mismatch");
        assert_eq!(p.raw_sw, res.raw_sw, "pair #{idx} raw_sw mismatch");
        assert_eq!(p.matched, res.matched, "pair #{idx} matched mismatch");
        assert_eq!(p.tier, res.tier, "pair #{idx} tier mismatch");
        assert_eq!(p.rank, res.rank, "pair #{idx} rank mismatch");
        assert_eq!(p.score, res.score, "pair #{idx} score mismatch");
        assert_eq!(p.mask, res.mask, "pair #{idx} mask mismatch");
        assert_eq!(p.acronym, res.acronym, "pair #{idx} acronym mismatch");
        assert_eq!(
            p.all_in_base, res.all_in_base,
            "pair #{idx} all_in_base mismatch"
        );
        let exp_spans: Vec<Span> = p
            .spans
            .iter()
            .map(|s| Span {
                atom: s.atom,
                field: s.field,
                start: s.start,
                len: s.len,
            })
            .collect();
        assert_eq!(exp_spans, res.spans, "pair #{idx} spans mismatch");
    }
}
