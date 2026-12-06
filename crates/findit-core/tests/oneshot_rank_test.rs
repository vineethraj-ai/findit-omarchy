//! Port of `engine/tests/oneshot_rank_test.zig` (S1 ranking, tiers, 1-byte atom basename check,
//! type/name/kind filters, sem stopping before ext).

use findit_core::query::{
    FilterKind, KindFilter, Query, TYPE_DOC, TYPE_IMAGE, TYPE_VIDEO, ext_in_type,
};
use findit_core::score::{self, Haystack, MatchOut, Scratch};

const FIXED_NOW_NS: i64 = 1_800_000_000 * 1_000_000_000;

#[test]
fn type_name_kind_folder_and_link() {
    let mut q_img = Query::default();
    q_img.parse(b"type:image", FIXED_NOW_NS, &mut || 0);
    assert_eq!(0, q_img.filter_error);
    assert_eq!(FilterKind::Types(TYPE_IMAGE), q_img.filters[0].kind);
    assert!(ext_in_type(TYPE_IMAGE, b"jpg"));
    assert!(!ext_in_type(TYPE_IMAGE, b"mp4"));
    assert!(!ext_in_type(TYPE_IMAGE, b"md"));

    let mut q_doc = Query::default();
    q_doc.parse(b"type:doc", FIXED_NOW_NS, &mut || 0);
    assert_eq!(FilterKind::Types(TYPE_DOC), q_doc.filters[0].kind);
    assert!(ext_in_type(TYPE_DOC, b"md"));
    assert!(ext_in_type(TYPE_DOC, b"txt"));

    let mut q_iv = Query::default();
    q_iv.parse(b"type:image,video", FIXED_NOW_NS, &mut || 0);
    assert_eq!(
        FilterKind::Types(TYPE_IMAGE | TYPE_VIDEO),
        q_iv.filters[0].kind
    );

    let mut q_name = Query::default();
    q_name.parse(b"name:notes report", FIXED_NOW_NS, &mut || 0);
    assert_eq!(1, q_name.n);
    assert_eq!(b"report", q_name.atom_text(&q_name.atoms[0]));
    match q_name.filters[0].kind {
        FilterKind::Name(s) => assert_eq!(b"notes", q_name.slice(s)),
        _ => panic!("expected name"),
    }

    let mut q_folder = Query::default();
    q_folder.parse(b"kind:folder", FIXED_NOW_NS, &mut || 0);
    assert_eq!(FilterKind::Kind(KindFilter::Dir), q_folder.filters[0].kind);

    let mut q_link = Query::default();
    q_link.parse(b"kind:link", FIXED_NOW_NS, &mut || 0);
    assert_eq!(
        FilterKind::Kind(KindFilter::Symlink),
        q_link.filters[0].kind
    );
}

#[test]
fn one_byte_atom_matches_the_basename_only() {
    let mut scratch = Scratch::default();
    let mut hay = Haystack::default();
    let mut m = MatchOut::default();

    let mut q_none = Query::default();
    q_none.parse(b"aaa v", FIXED_NOW_NS, &mut || 0);
    let r1 = score::score_candidate(
        &mut scratch,
        &mut hay,
        &mut m,
        &q_none,
        b"/tmp/fx/vvv/aaa.txt",
        FIXED_NOW_NS,
        FIXED_NOW_NS,
    );
    assert!(!r1.matched);

    let mut q_hit = Query::default();
    q_hit.parse(b"aaa a", FIXED_NOW_NS, &mut || 0);
    let r2 = score::score_candidate(
        &mut scratch,
        &mut hay,
        &mut m,
        &q_hit,
        b"/tmp/fx/vvv/aaa.txt",
        FIXED_NOW_NS,
        FIXED_NOW_NS,
    );
    assert!(r2.matched);
}

#[test]
fn unquoted_sem_stops_before_ext() {
    let mut q = Query::default();
    q.parse(b"sem:hello there ext:txt", FIXED_NOW_NS, &mut || 0);
    assert_eq!(0, q.filter_error);
    assert_eq!(2, q.n_filters);
    match q.filters[0].kind {
        FilterKind::Sem(s) => assert_eq!(b"hello there", q.slice(s)),
        _ => panic!("expected sem"),
    }
    match q.filters[1].kind {
        FilterKind::Ext(ext) => assert_eq!(b"txt", q.slice(ext.items[0])),
        _ => panic!("expected ext"),
    }
}

#[test]
fn exact_basename_outranks_a_frecent_prefix() {
    let mut q = Query::default();
    q.parse(b"widget", FIXED_NOW_NS, &mut || 0);

    let mut scratch = Scratch::default();
    let mut hay = Haystack::default();
    let mut m = MatchOut::default();

    let exact_res = score::score_candidate(
        &mut scratch,
        &mut hay,
        &mut m,
        &q,
        b"/tmp/fx/Widget.swift",
        FIXED_NOW_NS,
        FIXED_NOW_NS,
    );
    let prefix_res = score::score_candidate(
        &mut scratch,
        &mut hay,
        &mut m,
        &q,
        b"/tmp/fx/widget-extra-notes.swift",
        FIXED_NOW_NS,
        FIXED_NOW_NS,
    );
    assert!(exact_res.matched && prefix_res.matched);
    assert_eq!(score::TIER_EXACT, exact_res.tier);
    assert_eq!(score::TIER_PREFIX, prefix_res.tier);
    assert!(exact_res.tier < prefix_res.tier);
}
