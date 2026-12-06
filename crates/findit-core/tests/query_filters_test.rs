//! Port of `engine/tests/query_filters_test.zig`.

use findit_core::query::{FilterKind, IsFlag, KindFilter, Query};
use findit_core::score::{self, Haystack, MatchOut, Scratch};

const FIXED_NOW_NS: i64 = 1_800_000_000 * 1_000_000_000;

#[test]
fn query_filter_ext() {
    let mut q1 = Query::default();
    q1.parse(b"ext:swift", FIXED_NOW_NS, &mut || 0);
    assert_eq!(1, q1.n_filters);
    match q1.filters[0].kind {
        FilterKind::Ext(ext) => {
            assert_eq!(1, ext.n);
            assert_eq!(b"swift", q1.slice(ext.items[0]));
        }
        _ => panic!("expected ext"),
    }

    let mut q2 = Query::default();
    q2.parse(b"ext:swift,md", FIXED_NOW_NS, &mut || 0);
    match q2.filters[0].kind {
        FilterKind::Ext(ext) => {
            assert_eq!(2, ext.n);
            assert_eq!(b"swift", q2.slice(ext.items[0]));
            assert_eq!(b"md", q2.slice(ext.items[1]));
        }
        _ => panic!("expected ext"),
    }

    let mut q3 = Query::default();
    q3.parse(b"!ext:png", FIXED_NOW_NS, &mut || 0);
    assert!(q3.filters[0].neg);
}

#[test]
fn query_filter_size() {
    let mut q = Query::default();
    q.parse(b"size:>1kb", FIXED_NOW_NS, &mut || 0);
    assert_eq!(0, q.filter_error);
    match q.filters[0].kind {
        FilterKind::Size(rg) => {
            assert!(!rg.contains(0));
            assert!(!rg.contains(1024));
            assert!(rg.contains(2048));
        }
        _ => panic!("expected size"),
    }
}

#[test]
fn query_filter_dm_modified_date() {
    let mut q = Query::default();
    q.parse(b"dm:today", FIXED_NOW_NS, &mut || 0);
    assert_eq!(0, q.filter_error);
    match q.filters[0].kind {
        FilterKind::Dm(rg) => {
            assert!(rg.contains(FIXED_NOW_NS));
        }
        _ => panic!("expected dm"),
    }
}

#[test]
fn query_filter_path() {
    let mut q = Query::default();
    q.parse(b"parser path:src/compiler", FIXED_NOW_NS, &mut || 0);
    assert_eq!(1, q.n);
    assert_eq!(b"parser", q.atom_text(&q.atoms[0]));
    match q.filters[0].kind {
        FilterKind::Path(s) => assert_eq!(b"src/compiler", q.slice(s)),
        _ => panic!("expected path"),
    }
}

#[test]
fn query_filter_in_and_scope() {
    let mut q = Query::default();
    q.parse(b"txt in:src", FIXED_NOW_NS, &mut || 0);
    assert_eq!(1, q.n);
    assert_eq!(b"txt", q.atom_text(&q.atoms[0]));
    match q.filters[0].kind {
        FilterKind::In(s) => assert_eq!(b"src", q.slice(s)),
        _ => panic!("expected in"),
    }
}

#[test]
fn query_filter_kind() {
    for (raw, expected) in [
        ("kind:file", KindFilter::File),
        ("kind:dir", KindFilter::Dir),
        ("kind:folder", KindFilter::Dir),
    ] {
        let mut q = Query::default();
        q.parse(raw.as_bytes(), FIXED_NOW_NS, &mut || 0);
        assert_eq!(FilterKind::Kind(expected), q.filters[0].kind);
    }
}

#[test]
fn query_filter_is() {
    let mut q = Query::default();
    q.parse(b"is:hidden", FIXED_NOW_NS, &mut || 0);
    assert_eq!(FilterKind::Is(IsFlag::Hidden), q.filters[0].kind);
}

#[test]
fn query_filter_exact_quote() {
    let mut q = Query::default();
    q.parse(b"\"draft_v1\"", FIXED_NOW_NS, &mut || 0);
    assert_eq!(1, q.n);
    assert!(q.atoms[0].exact);
    assert_eq!(b"draft_v1", q.atom_text(&q.atoms[0]));

    let mut scratch = Scratch::default();
    let mut hay = Haystack::default();
    let mut m = MatchOut::default();

    let s1 = score::score_candidate(
        &mut scratch,
        &mut hay,
        &mut m,
        &q,
        b"/tmp/fx/draft_v1.md",
        FIXED_NOW_NS,
        FIXED_NOW_NS,
    );
    assert!(s1.matched);

    let s2 = score::score_candidate(
        &mut scratch,
        &mut hay,
        &mut m,
        &q,
        b"/tmp/fx/drafting.md",
        FIXED_NOW_NS,
        FIXED_NOW_NS,
    );
    assert!(!s2.matched);
}

#[test]
fn query_filter_filter_error_and_content_rejection() {
    let mut q_bad = Query::default();
    q_bad.parse(b"file ext:", FIXED_NOW_NS, &mut || 0);
    assert_eq!(6, q_bad.filter_error);
    assert_eq!(1, q_bad.n);
    assert_eq!(b"file", q_bad.atom_text(&q_bad.atoms[0]));

    let mut q_content_empty = Query::default();
    q_content_empty.parse(b"content: file", FIXED_NOW_NS, &mut || 0);
    assert_eq!(1, q_content_empty.filter_error);
    assert_eq!(1, q_content_empty.n);
}

#[test]
fn query_filter_acronym_matching() {
    let mut q = Query::default();
    q.parse(b"as", FIXED_NOW_NS, &mut || 0);
    assert!(q.atoms[0].acronym_ok);

    let mut scratch = Scratch::default();
    let mut hay = Haystack::default();
    let mut m = MatchOut::default();

    let res = score::score_candidate(
        &mut scratch,
        &mut hay,
        &mut m,
        &q,
        b"/tmp/fx/AuthService.swift",
        FIXED_NOW_NS,
        FIXED_NOW_NS,
    );
    assert!(res.matched);
    assert!(res.acronym);
    assert_eq!(score::TIER_ACRONYM, res.tier);
    assert!(res.score <= score::ACRONYM_SCORE_CAP);
}

#[test]
fn query_filter_match_spans() {
    let mut q = Query::default();
    q.parse(b"src bar", FIXED_NOW_NS, &mut || 0);

    let mut scratch = Scratch::default();
    let mut hay = Haystack::default();
    let mut m = MatchOut::default();

    let res = score::score_candidate(
        &mut scratch,
        &mut hay,
        &mut m,
        &q,
        b"/tmp/fx/src/foo/bar.rs",
        FIXED_NOW_NS,
        FIXED_NOW_NS,
    );
    assert!(res.matched);
    assert_ne!(0, res.mask & (1 << 0));
    assert_ne!(0, res.mask & (1 << 1));
    assert!(res.spans.len() >= 2);
}

/// M2-047: `from:` takes a bare host; `origin:` a closed set of states.
#[test]
fn query_filter_from_and_origin() {
    use findit_core::query::OriginFilter;
    let mut q = Query::default();
    q.parse(
        b"report from:Files.Example.COM. !origin:ambiguous",
        FIXED_NOW_NS,
        &mut || 0,
    );
    assert_eq!(0, q.filter_error);
    assert_eq!(2, q.n_filters);
    match q.filters[0].kind {
        FilterKind::From(host) => assert_eq!(b"files.example.com", q.slice(host)),
        _ => panic!("expected from"),
    }
    assert!(q.filters[1].neg);
    assert_eq!(
        FilterKind::Origin(OriginFilter::Ambiguous),
        q.filters[1].kind
    );
    for (raw, want) in [
        ("origin:unknown", OriginFilter::Unknown),
        ("origin:missing", OriginFilter::Unknown),
        ("origin:KNOWN", OriginFilter::Known),
        ("origin:quarantined", OriginFilter::Quarantined),
    ] {
        let mut q = Query::default();
        q.parse(raw.as_bytes(), FIXED_NOW_NS, &mut || 0);
        assert_eq!(FilterKind::Origin(want), q.filters[0].kind, "{raw}");
    }
    for bad in [
        "from:https://example.com",
        "from:example.com/x",
        "from:.example.com",
        "from:a..b",
        "from:*.example.com",
        "from:example.com:443",
        "origin:somewhere",
    ] {
        let mut q = Query::default();
        q.parse(bad.as_bytes(), FIXED_NOW_NS, &mut || 0);
        assert_ne!(0, q.filter_error, "{bad}");
    }
}
