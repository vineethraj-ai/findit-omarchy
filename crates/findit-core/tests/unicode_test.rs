//! Port of `engine/tests/unicode_test.zig` (plus `fold.zig` café/Ångström/dakuten
//! query + span test cases over the S1 query/score/fold pipeline).

use findit_core::query::Query;
use findit_core::score::{self, Haystack, MatchOut, Scratch};
use findit_core::text::fold::fold;

const FIXED_NOW_NS: i64 = 1_800_000_000 * 1_000_000_000;

fn run_search<'a>(files: &[&'a str], query_str: &str) -> Vec<(&'a str, score::CandidateScore)> {
    let mut q = Query::default();
    q.parse(query_str.as_bytes(), FIXED_NOW_NS, &mut || 0);

    let mut scratch = Scratch::default();
    let mut hay = Haystack::default();
    let mut m = MatchOut::default();

    let mut hits = Vec::new();
    for &f in files {
        let full = format!("/tmp/fx/{f}");
        let res = score::score_candidate(
            &mut scratch,
            &mut hay,
            &mut m,
            &q,
            full.as_bytes(),
            FIXED_NOW_NS - 1_000_000_000,
            FIXED_NOW_NS,
        );
        if res.matched {
            hits.push((f, res));
        }
    }
    hits.sort_by(|a, b| {
        a.1.tier
            .cmp(&b.1.tier)
            .then_with(|| b.1.rank.cmp(&a.1.rank))
            .then_with(|| b.1.score.cmp(&a.1.score))
            .then_with(|| a.0.len().cmp(&b.0.len()))
    });
    hits
}

fn has_suffix(hits: &[(&str, score::CandidateScore)], suffix: &str) -> bool {
    hits.iter().any(|(p, _)| p.ends_with(suffix))
}

#[test]
fn unicode_fold_unit_check() {
    let mut buf = [0u8; 64];
    let folded_e = fold(&mut buf, "É".as_bytes());
    assert_ne!("É".as_bytes(), folded_e);
    assert_eq!(b"e", folded_e);
}

#[test]
fn unicode_search_cafe_nfc_and_nfd_both_ways() {
    let nfc_name = "caf\u{e9}_nfc.txt";
    let nfd_name = "cafe\u{301}_nfd.txt";
    let files = [nfc_name, nfd_name];

    let res_nfc = run_search(&files, "caf\u{e9}");
    assert!(has_suffix(&res_nfc, nfc_name));
    assert!(has_suffix(&res_nfc, nfd_name));

    let res_nfd = run_search(&files, "cafe\u{301}");
    assert!(has_suffix(&res_nfd, nfc_name));
    assert!(has_suffix(&res_nfd, nfd_name));

    let res_upper = run_search(&files, "CAF\u{c9}");
    assert!(has_suffix(&res_upper, nfc_name));
    assert!(has_suffix(&res_upper, nfd_name));
}

#[test]
fn unicode_search_angstrom_both_ways() {
    let nfc_ang = "\u{c5}ngstr\u{f6}m.txt";
    let nfd_ang = "A\u{30a}ngstr\u{f6}m_decomp.txt";
    let files = [nfc_ang, nfd_ang];

    let res1 = run_search(&files, "\u{c5}ngstr\u{f6}m");
    assert!(has_suffix(&res1, nfc_ang));
    assert!(has_suffix(&res1, nfd_ang));

    let res2 = run_search(&files, "\u{e5}ngstr\u{f6}m");
    assert!(has_suffix(&res2, nfc_ang));
    assert!(has_suffix(&res2, nfd_ang));
}

#[test]
fn unicode_search_ga_both_ways_dakuten_voiced_sound_mark() {
    let nfc_ga = "\u{304c}.txt";
    let nfd_ga = "\u{304b}\u{3099}_decomp.txt";
    let files = [nfc_ga, nfd_ga];

    let res1 = run_search(&files, "\u{304c}");
    assert!(has_suffix(&res1, nfc_ga));
    assert!(has_suffix(&res1, nfd_ga));

    let res2 = run_search(&files, "\u{304b}\u{3099}");
    assert!(has_suffix(&res2, nfc_ga));
    assert!(has_suffix(&res2, nfd_ga));
}

#[test]
fn engine_cafe_angstrom_dakuten_match_both_ways() {
    let names = [
        "caf\u{e9}.txt",
        "\u{c5}ngstr\u{f6}m.md",
        "\u{304c}.txt",
        "notes/cafe\u{301}-menu.pdf",
        "plain.txt",
        "na\u{ef}ve.txt",
        "r\u{e9}sum\u{e9}.pdf",
        "\u{dc}n\u{ef}code \u{d1}ame.md",
        "unicode.md",
        "Stra\u{df}e.txt",
        "\u{130}stanbul.txt",
    ];

    let cases: &[(&str, &str, usize)] = &[
        ("caf\u{e9}", "caf\u{e9}.txt", 2),
        ("cafe\u{301}", "caf\u{e9}.txt", 2),
        ("CAF\u{c9}", "caf\u{e9}.txt", 2),
        ("\u{c5}ngstr\u{f6}m", "\u{c5}ngstr\u{f6}m.md", 1),
        ("A\u{30a}ngstro\u{308}m", "\u{c5}ngstr\u{f6}m.md", 1),
        ("angstrom", "\u{c5}ngstr\u{f6}m.md", 1),
        ("\u{304c}", "\u{304c}.txt", 1),
        ("\u{304b}\u{309b}", "\u{304c}.txt", 1),
        ("\u{304b}\u{3099}", "\u{304c}.txt", 1),
        ("\u{304b}", "\u{304c}.txt", 1),
        ("naive", "na\u{ef}ve.txt", 1),
        ("na\u{ef}ve", "na\u{ef}ve.txt", 1),
        ("resume", "r\u{e9}sum\u{e9}.pdf", 1),
        ("r\u{e9}sum\u{e9}", "r\u{e9}sum\u{e9}.pdf", 1),
        ("strasse", "Stra\u{df}e.txt", 1),
        ("Stra\u{df}e", "Stra\u{df}e.txt", 1),
        ("istanbul", "\u{130}stanbul.txt", 1),
        ("\u{130}stanbul", "\u{130}stanbul.txt", 1),
    ];

    for &(q, want, n) in cases {
        let res = run_search(&names, q);
        assert_eq!(n, res.len(), "query {q:?}");
        if n > 0 && !want.is_empty() {
            assert!(res[0].0.ends_with(want));
        }
    }

    let res = run_search(&names, "naive");
    assert_eq!(1, res.len());
    let (name, sc) = &res[0];
    let mut seen = 0;
    for s in &sc.spans {
        if s.field != 0 {
            continue;
        }
        seen += 1;
        assert_eq!(0, s.start);
        assert_eq!("na\u{ef}ve".len() as u16, s.len);
        assert_eq!(
            "na\u{ef}ve",
            &name[s.start as usize..(s.start + s.len) as usize]
        );
    }
    assert!(seen >= 1);
}
