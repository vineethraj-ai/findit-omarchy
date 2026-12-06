//! Port of `engine/tests/query_test.zig`.

use findit_core::query::Query;
use findit_core::score::{self, Haystack, MatchOut, Scratch};

const FIXED_NOW_NS: i64 = 1_800_000_000 * 1_000_000_000;

fn search_fixture<'a>(files: &[&'a str], query_str: &str) -> Vec<(&'a str, score::CandidateScore)> {
    let mut q = Query::default();
    q.parse(query_str.as_bytes(), FIXED_NOW_NS, &mut || 0);

    let mut scratch = Scratch::default();
    let mut hay = Haystack::default();
    let mut m = MatchOut::default();

    let mut hits = Vec::new();
    for (idx, &f) in files.iter().enumerate() {
        let full = format!("/tmp/fx/{f}");
        if q.n == 1 && !q.has_multi {
            hay.build_from_path(full.as_bytes());
            if hay.base().starts_with(q.atom_text(&q.atoms[0])) {
                let res = score::score_candidate(
                    &mut scratch,
                    &mut hay,
                    &mut m,
                    &q,
                    full.as_bytes(),
                    FIXED_NOW_NS - (idx as i64) * 1_000_000,
                    FIXED_NOW_NS,
                );
                hits.push((f, res));
            }
            continue;
        }
        let res = score::score_candidate(
            &mut scratch,
            &mut hay,
            &mut m,
            &q,
            full.as_bytes(),
            FIXED_NOW_NS - (idx as i64) * 1_000_000,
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

fn has_rel(hits: &[(&str, score::CandidateScore)], rel: &str) -> bool {
    hits.iter().any(|(p, _)| *p == rel)
}

fn index_of_rel(hits: &[(&str, score::CandidateScore)], rel: &str) -> Option<usize> {
    hits.iter().position(|(p, _)| *p == rel)
}

#[test]
fn c_abi_query_and_any_order() {
    let files = ["bar/foo.txt", "FooBar.swift", "foo_bar.c", "foo.txt"];

    let res1 = search_fixture(&files, "foo bar");
    assert!(has_rel(&res1, "bar/foo.txt"));
    assert!(has_rel(&res1, "FooBar.swift"));
    assert!(has_rel(&res1, "foo_bar.c"));
    assert!(!has_rel(&res1, "foo.txt"));

    let res2 = search_fixture(&files, "BAR foo");
    assert_eq!(res1.len(), res2.len());
    assert!(has_rel(&res2, "bar/foo.txt"));
    assert!(has_rel(&res2, "FooBar.swift"));
    assert!(has_rel(&res2, "foo_bar.c"));
    assert!(!has_rel(&res2, "foo.txt"));
}

#[test]
fn c_abi_query_path_component_survives_scoring() {
    let files = ["src/foo/bar.rs", "other/bar.rs", "src/baz.rs"];
    let res = search_fixture(&files, "src \"bar\"");
    assert!(!res.is_empty());
    assert_eq!("src/foo/bar.rs", res[0].0);
    assert!(!has_rel(&res, "other/bar.rs"));
    assert!(!has_rel(&res, "src/baz.rs"));
    assert!(res[0].1.score > 0);
}

#[test]
fn c_abi_query_1_byte_atoms() {
    let files = ["foo", "xfoo", "alpha.txt", "beta.txt"];

    let res_foo = search_fixture(&files, "foo");
    assert!(has_rel(&res_foo, "foo"));
    assert!(has_rel(&res_foo, "xfoo"));

    let res_a_foo = search_fixture(&files, "a foo");
    assert!(res_a_foo.len() <= res_foo.len());
    for (p, _) in &res_a_foo {
        assert!(has_rel(&res_foo, p));
        assert!(p.contains('a'));
    }

    let res_solo = search_fixture(&files, "a");
    assert_eq!(1, res_solo.len());
    assert_eq!("alpha.txt", res_solo[0].0);
}

#[test]
fn c_abi_query_atom_cap_9_atoms_behave_like_first_8() {
    let files = ["a1 b2 c3 d4 e5 f6 g7 h8.txt", "zzz.txt"];
    let res8 = search_fixture(&files, "a1 b2 c3 d4 e5 f6 g7 h8");
    let res9 = search_fixture(&files, "a1 b2 c3 d4 e5 f6 g7 h8 qqq");
    assert_eq!(1, res8.len());
    assert_eq!(res8.len(), res9.len());
    assert_eq!(res8[0].0, res9[0].0);
    assert_eq!(res8[0].1.score, res9[0].1.score);
}

#[test]
fn c_abi_query_ranking_exact_basename_bonus_and_readme() {
    let files = [
        "foo",
        "foo.txt",
        "README.md",
        "some/deep/path/readme-notes-old.txt",
    ];
    let res_foo = search_fixture(&files, "foo");
    assert!(!res_foo.is_empty());
    assert_eq!("foo", res_foo[0].0);
    assert!(res_foo[0].1.score >= 900);
    assert!(res_foo[0].1.all_in_base);

    let res_readme = search_fixture(&files, "readme");
    let idx_top = index_of_rel(&res_readme, "README.md");
    let idx_deep = index_of_rel(&res_readme, "some/deep/path/readme-notes-old.txt");
    assert!(idx_top.is_some());
    assert!(idx_deep.is_some());
    assert!(idx_top.unwrap() < idx_deep.unwrap());
}
