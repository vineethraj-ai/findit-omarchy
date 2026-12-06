//! Boolean query grammar: OR, grouping, precedence and explicit error states.

use findit_core::query::{FilterKind, Query};

fn parse(raw: &str) -> Query {
    let mut q = Query::default();
    q.parse(raw.as_bytes(), 0, &mut || 0);
    q
}

fn needles(q: &Query) -> Vec<String> {
    q.groups()
        .iter()
        .map(|g| String::from_utf8(q.group_needle(g).to_vec()).unwrap())
        .collect()
}

#[test]
fn or_creates_one_group_per_branch() {
    let q = parse("report OR invoice");
    assert!(q.boolean);
    assert!(q.is_or());
    assert_eq!(q.n_groups, 2);
    assert_eq!(needles(&q), ["report", "invoice"]);
    assert_eq!(q.atom_text(&q.atoms[0]), b"report");
}

#[test]
fn implicit_and_binds_tighter_than_or() {
    let q = parse("quarterly report OR draft invoice");
    assert!(q.is_or());
    assert_eq!(q.n_groups, 2);
    assert_eq!(needles(&q), ["quarterly report", "draft invoice"]);
}

#[test]
fn parentheses_distribute_across_and() {
    let q = parse("(report OR invoice) ext:pdf");
    assert!(q.is_or());
    assert_eq!(q.n_groups, 2);
    assert_eq!(needles(&q), ["report", "invoice"]);
    assert_eq!(q.n_filters, 1);
    assert!(matches!(q.filters[0].kind, FilterKind::Ext(_)));
}

#[test]
fn parentheses_can_group_an_and_chain() {
    let q = parse("(a b) OR (c d)");
    assert!(q.is_or());
    assert_eq!(q.n_groups, 2);
    assert_eq!(needles(&q), ["a b", "c d"]);

    let nested = parse("(a OR b) (c OR d)");
    assert!(nested.is_or());
    assert_eq!(nested.n_groups, 4);
    assert_eq!(needles(&nested), ["a c", "a d", "b c", "b d"]);
}

#[test]
fn negation_stays_inside_its_branch() {
    let q = parse("report !draft OR invoice");
    assert!(q.is_or());
    let first = q.groups()[0];
    assert_eq!(q.group_negated(&first).len(), 1);
    assert_eq!(q.atom_text(&q.group_negated(&first)[0]), b"draft");
    let second = q.groups()[1];
    assert!(q.group_negated(&second).is_empty());
}

#[test]
fn filters_apply_to_the_whole_expression() {
    let q = parse("report OR invoice ext:pdf");
    assert_eq!(q.n_filters, 1);
    assert!(q.is_or());
    assert_eq!(needles(&q), ["report", "invoice"]);
}

#[test]
fn a_filter_only_branch_is_an_explicit_error() {
    let q = parse("ext:pdf OR invoice");
    assert_ne!(q.filter_error, 0);
}

#[test]
fn an_empty_group_is_an_explicit_error() {
    let q = parse("()");
    assert_ne!(q.filter_error, 0);
    let filtered = parse("(ext:pdf)");
    assert_eq!(filtered.filter_error, 0);
    assert_eq!(filtered.n_filters, 1);
}

#[test]
fn dangling_or_is_an_explicit_error() {
    let q = parse("report OR");
    assert_ne!(q.filter_error, 0);
}

#[test]
fn unmatched_parenthesis_is_an_explicit_error() {
    let q = parse("(report OR invoice");
    assert_ne!(q.filter_error, 0);
}

#[test]
fn negating_a_group_is_refused_not_guessed() {
    let q = parse("!(report OR invoice)");
    assert_ne!(q.filter_error, 0);
}

#[test]
fn bare_or_and_quoted_or_stay_atoms() {
    let bare = parse("or");
    assert!(!bare.boolean);
    assert_eq!(bare.n, 1);
    assert_eq!(bare.atom_text(&bare.atoms[0]), b"or");

    let quoted = parse("\"OR\" report");
    assert!(!quoted.boolean);
    assert_eq!(quoted.n, 2);
    assert_eq!(quoted.atom_text(&quoted.atoms[0]), b"or");
}

#[test]
fn a_lowercase_or_inside_a_word_is_not_an_operator() {
    let q = parse("order work");
    assert!(!q.boolean);
    assert_eq!(q.n, 2);
}

#[test]
fn extra_branches_are_capped_with_an_error_not_silence() {
    let q = parse("a OR b OR c OR d OR e OR f OR g OR h OR i OR j");
    assert_ne!(q.filter_error, 0);
    assert!(q.n_groups <= findit_core::query::MAX_GROUPS);
}

#[test]
fn exact_quoted_atoms_keep_exact_semantics_in_a_branch() {
    let q = parse("\"draft report\" OR invoice");
    assert!(q.is_or());
    assert!(q.atoms[0].exact);
    assert_eq!(q.atom_text(&q.atoms[0]), b"draft report");
}

fn group_pos(q: &Query, index: usize) -> Vec<String> {
    q.group_atoms(&q.groups()[index])
        .iter()
        .map(|a| String::from_utf8(q.atom_text(a).to_vec()).unwrap())
        .collect()
}

fn group_neg(q: &Query, index: usize) -> Vec<String> {
    q.group_negated(&q.groups()[index])
        .iter()
        .map(|a| String::from_utf8(q.atom_text(a).to_vec()).unwrap())
        .collect()
}

#[test]
fn five_or_terms_are_committed_exactly_once() {
    let q = parse("alpha OR beta OR gamma OR delta OR epsilon");
    assert_eq!(q.filter_error, 0);
    assert_eq!(q.n, 5, "each branch contributes one positive atom");
    assert_eq!(q.n_groups, 5);
    assert_eq!(
        (0..5).map(|i| group_pos(&q, i)).collect::<Vec<_>>(),
        [
            vec!["alpha".to_string()],
            vec!["beta".to_string()],
            vec!["gamma".to_string()],
            vec!["delta".to_string()],
            vec!["epsilon".to_string()],
        ]
    );
    assert_eq!(needles(&q), ["alpha", "beta", "gamma", "delta", "epsilon"]);
}

#[test]
fn nested_groups_keep_their_atom_slices_and_masks() {
    let q = parse("(alpha OR beta) (gamma OR delta)");
    assert_eq!(q.filter_error, 0);
    assert_eq!(q.n_groups, 4);
    assert_eq!(q.n, 8);
    assert_eq!(group_pos(&q, 0), ["alpha", "gamma"]);
    assert_eq!(group_pos(&q, 1), ["alpha", "delta"]);
    assert_eq!(group_pos(&q, 2), ["beta", "gamma"]);
    assert_eq!(group_pos(&q, 3), ["beta", "delta"]);
    assert_eq!(
        needles(&q),
        ["alpha gamma", "alpha delta", "beta gamma", "beta delta"]
    );
    // Group atom ranges are contiguous and cover every committed atom once.
    for (index, group) in q.groups().iter().enumerate() {
        assert_eq!(group.atom_start as usize, index * 2);
        assert_eq!(group.atom_len, 2);
    }
}

#[test]
fn branch_negations_survive_commit() {
    let q = parse("report !a !b !c !d OR invoice !secret");
    assert_eq!(q.filter_error, 0);
    assert_eq!(q.n, 2);
    assert_eq!(q.n_neg, 5);
    assert_eq!(group_pos(&q, 0), ["report"]);
    assert_eq!(group_neg(&q, 0), ["a", "b", "c", "d"]);
    assert_eq!(group_pos(&q, 1), ["invoice"]);
    assert_eq!(group_neg(&q, 1), ["secret"]);
}

#[test]
fn aggregate_positive_atoms_may_reach_the_cap_but_not_exceed_it() {
    let at_cap = parse("a b OR c d OR e f OR g h");
    assert_eq!(at_cap.filter_error, 0);
    assert_eq!(at_cap.n, 8);
    assert_eq!(at_cap.n_groups, 4);

    let over = parse("a b OR c d OR e f OR g h OR i");
    assert_ne!(over.filter_error, 0);
    assert!(over.n <= findit_core::query::MAX_ATOMS);
}

#[test]
fn aggregate_negation_overflow_is_visible() {
    let q = parse("a !b !c !d !e !f OR a !g !h !i !j");
    assert_ne!(q.filter_error, 0);
    assert!(q.n_neg <= findit_core::query::MAX_ATOMS);
}

#[test]
fn redundant_parentheses_keep_ranking_inputs_consistent() {
    let plain = parse("report invoice");
    let grouped = parse("((report invoice))");
    assert_eq!(grouped.filter_error, 0);
    assert!(!grouped.is_or());
    assert_eq!(grouped.n_groups, 1);
    assert_eq!(grouped.n, plain.n);
    assert_eq!(grouped.needle(), plain.needle());
    assert_eq!(group_pos(&grouped, 0), group_pos(&plain, 0));
}

#[test]
fn regex_values_keep_their_parentheses_inside_boolean_queries() {
    let q = parse("report OR invoice re:(draft|final)");
    assert_eq!(q.filter_error, 0);
    assert_eq!(q.n_filters, 1);
    match q.filters[0].kind {
        FilterKind::Re(term) => assert_eq!(q.slice(term.pattern), b"(draft|final)"),
        _ => panic!("expected a regex filter"),
    }

    let flags = parse("report OR invoice re:(?i)invoice");
    assert_eq!(flags.filter_error, 0);
    match flags.filters[0].kind {
        FilterKind::Re(term) => assert_eq!(flags.slice(term.pattern), b"(?i)invoice"),
        _ => panic!("expected a regex filter"),
    }

    let path = parse("(report OR invoice) pathre:^src/(draft|final)/");
    assert_eq!(path.filter_error, 0);
    match path.filters[0].kind {
        FilterKind::Re(term) => {
            assert!(term.on_path);
            assert_eq!(path.slice(term.pattern), b"^src/(draft|final)/");
        }
        _ => panic!("expected a path regex filter"),
    }
}

#[test]
fn escaped_and_quoted_regex_values_stay_one_term() {
    let escaped = parse("report OR invoice re:\\(draft\\)");
    assert_eq!(escaped.filter_error, 0);
    match escaped.filters[0].kind {
        FilterKind::Re(term) => assert_eq!(escaped.slice(term.pattern), b"\\(draft\\)"),
        _ => panic!("expected a regex filter"),
    }

    let quoted = parse("report OR invoice re:\"^(draft|final) \"");
    assert_eq!(quoted.filter_error, 0);
    match quoted.filters[0].kind {
        FilterKind::Re(term) => assert_eq!(quoted.slice(term.pattern), b"^(draft|final) "),
        _ => panic!("expected a regex filter"),
    }
}

#[test]
fn negated_regex_filters_apply_globally() {
    let q = parse("report OR invoice !re:(draft|final)");
    assert_eq!(q.filter_error, 0);
    assert_eq!(q.n_filters, 1);
    assert!(q.filters[0].neg);
}
