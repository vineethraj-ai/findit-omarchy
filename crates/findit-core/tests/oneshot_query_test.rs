//! Port of `engine/tests/oneshot_query_test.zig` (query parser, glob, regex, tag parsing & validation).

use findit_core::query::regex::Program;
use findit_core::query::{FilterKind, Query};

const FIXED_NOW_NS: i64 = 1_800_000_000 * 1_000_000_000;

#[test]
fn glob_basename_patterns_path_patterns_negation() {
    let mut q1 = Query::default();
    q1.parse(b"glob:*.swift", FIXED_NOW_NS, &mut || 0);
    assert_eq!(0, q1.filter_error);
    assert_eq!(1, q1.n_filters);
    match q1.filters[0].kind {
        FilterKind::Glob(gt) => {
            assert!(!gt.anchored);
            assert_eq!(b"*.swift", q1.slice(gt.pattern));
        }
        _ => panic!("expected glob"),
    }

    let mut q2 = Query::default();
    q2.parse(b"glob:src/**/test_*.rs", FIXED_NOW_NS, &mut || 0);
    match q2.filters[0].kind {
        FilterKind::Glob(gt) => {
            assert!(gt.anchored);
            assert_eq!(b"src/**/test_*.rs", q2.slice(gt.pattern));
        }
        _ => panic!("expected glob"),
    }

    let mut q3 = Query::default();
    q3.parse(b"glob:*.js !glob:*.min.js", FIXED_NOW_NS, &mut || 0);
    assert_eq!(2, q3.n_filters);
    assert!(!q3.filters[0].neg);
    assert!(q3.filters[1].neg);

    let mut q4 = Query::default();
    q4.parse(b"glob:README.*", FIXED_NOW_NS, &mut || 0);
    match q4.filters[0].kind {
        FilterKind::Glob(gt) => assert_eq!(b"readme.*", q4.slice(gt.pattern)),
        _ => panic!("expected glob"),
    }

    let mut q_bad = Query::default();
    q_bad.parse(b"glob:", FIXED_NOW_NS, &mut || 0);
    assert_ne!(0, q_bad.filter_error);
}

#[test]
fn re_basename_by_default_pathre_for_the_whole_path() {
    let mut q1 = Query::default();
    q1.parse(b"re:invoice-\\d+", FIXED_NOW_NS, &mut || 0);
    assert_eq!(0, q1.filter_error);
    match q1.filters[0].kind {
        FilterKind::Re(rt) => {
            assert!(!rt.on_path);
            assert_eq!(b"invoice-\\d+", q1.slice(rt.pattern));
            let mut prog = Program::compile(q1.slice(rt.pattern)).unwrap();
            assert!(prog.is_match_once(b"invoice-42.md"));
            assert!(prog.is_match_once(b"invoice-7.md"));
            assert!(!prog.is_match_once(b"README.md"));
        }
        _ => panic!("expected re"),
    }

    let mut q2 = Query::default();
    q2.parse(b"pathre:core/test_.*\\.swift$", FIXED_NOW_NS, &mut || 0);
    match q2.filters[0].kind {
        FilterKind::Re(rt) => {
            assert!(rt.on_path);
            let mut prog = Program::compile(q2.slice(rt.pattern)).unwrap();
            assert!(prog.is_match_once(b"/root/src/core/test_parser.swift"));
            assert!(!prog.is_match_once(b"/root/src/core/main.swift"));
        }
        _ => panic!("expected pathre"),
    }

    let mut q3 = Query::default();
    q3.parse(b"re:(?i)readme", FIXED_NOW_NS, &mut || 0);
    match q3.filters[0].kind {
        FilterKind::Re(rt) => {
            let mut prog = Program::compile(q3.slice(rt.pattern)).unwrap();
            assert!(prog.is_match_once(b"README.md"));
        }
        _ => panic!("expected re"),
    }
}

#[test]
fn re_an_invalid_pattern_is_a_filter_error_and_the_rest_of_the_query_still_runs() {
    let mut q = Query::default();
    q.parse(b"ext:md re:(", FIXED_NOW_NS, &mut || 0);
    assert_eq!(8, q.filter_error);
    assert_eq!(1, q.n_filters);
    match q.filters[0].kind {
        FilterKind::Ext(ext) => assert_eq!(b"md", q.slice(ext.items[0])),
        _ => panic!("expected ext"),
    }

    for bad in [
        b"re:[a-".as_slice(),
        b"re:*x",
        b"re:(a)\\1",
        b"re:(?=x)",
        b"pathre:",
    ] {
        let mut qb = Query::default();
        qb.parse(bad, FIXED_NOW_NS, &mut || 0);
        assert_ne!(0, qb.filter_error);
    }
}

#[test]
fn re_a_pathological_pattern_cannot_hang_the_search() {
    let mut q = Query::default();
    q.parse(b"re:(a+)+$", FIXED_NOW_NS, &mut || 0);
    assert_eq!(0, q.filter_error);
    match q.filters[0].kind {
        FilterKind::Re(rt) => {
            let mut prog = Program::compile(q.slice(rt.pattern)).unwrap();
            let mut input = vec![b'a'; 64];
            input.push(b'b');
            assert!(!prog.is_match_once(&input));
            assert!(prog.budget_exhausted);
        }
        _ => panic!("expected re"),
    }
}

#[test]
fn tag_filters_over_the_side_table_comma_lists_negation() {
    let mut q1 = Query::default();
    q1.parse(b"tag:RED", FIXED_NOW_NS, &mut || 0);
    assert_eq!(0, q1.filter_error);
    match q1.filters[0].kind {
        FilterKind::Tag(tl) => {
            assert_eq!(1, tl.n);
            assert_eq!(b"red", q1.slice(tl.items[0]));
        }
        _ => panic!("expected tag"),
    }

    let mut q2 = Query::default();
    q2.parse(b"tag:red,blue", FIXED_NOW_NS, &mut || 0);
    match q2.filters[0].kind {
        FilterKind::Tag(tl) => {
            assert_eq!(2, tl.n);
            assert_eq!(b"red", q2.slice(tl.items[0]));
            assert_eq!(b"blue", q2.slice(tl.items[1]));
        }
        _ => panic!("expected tag"),
    }

    let mut q_bad = Query::default();
    q_bad.parse(b"tag:", FIXED_NOW_NS, &mut || 0);
    assert_ne!(0, q_bad.filter_error);
}
