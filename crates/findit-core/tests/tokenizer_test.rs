//! Port of `engine/tests/tokenizer_test.zig`.

use findit_core::text::fold::fold;
use findit_core::text::tokenize::tokenize;

fn check_tokens(input: &str, expected: &[&str], expected_joined: &str) {
    let tokens = tokenize(input.as_bytes());
    assert_eq!(expected.len(), tokens.len());
    for (exp, got) in expected.iter().zip(&tokens) {
        assert_eq!(exp.as_bytes(), got.as_slice());
    }
    let joined: Vec<String> = tokens
        .into_iter()
        .map(|t| String::from_utf8(t).unwrap())
        .collect();
    assert_eq!(expected_joined, joined.join(" "));
}

#[test]
fn tokenizer_brief_a_rows() {
    check_tokens(
        "AuthService.swift",
        &["auth", "service", "swift"],
        "auth service swift",
    );
    check_tokens(
        "foo_bar-baz.qux",
        &["foo", "bar", "baz", "qux"],
        "foo bar baz qux",
    );
    check_tokens("v2Thing", &["v", "2", "thing"], "v 2 thing");
}

#[test]
fn tokenizer_brief_e_specific_additions() {
    check_tokens("HTTPServer", &["http", "server"], "http server");
    check_tokens("iOS15Beta", &["i", "os", "15", "beta"], "i os 15 beta");
    check_tokens("README", &["readme"], "readme");
    check_tokens("a.b.c", &["a", "b", "c"], "a b c");
}

#[test]
fn tokenizer_paths_delimiters_and_edge_cases() {
    check_tokens(
        "src/foo/bar.rs",
        &["src", "foo", "bar", "rs"],
        "src foo bar rs",
    );
    check_tokens("", &[], "");
    check_tokens("___", &[], "");
    check_tokens(".../---", &[], "");
    check_tokens("   \t\n  ", &[], "");
    check_tokens("a", &["a"], "a");
    check_tokens("Z", &["z"], "z");
    check_tokens("9", &["9"], "9");
    check_tokens("v2", &["v", "2"], "v 2");
    check_tokens("2v", &["2", "v"], "2 v");
    check_tokens(
        "version_2_10_release",
        &["version", "2", "10", "release"],
        "version 2 10 release",
    );
    check_tokens("__init__.py", &["init", "py"], "init py");
    check_tokens("/usr/local/bin/", &["usr", "local", "bin"], "usr local bin");
}

#[test]
fn tokenizer_non_ascii_byte_passthrough() {
    let tokens = tokenize("café_LATTE".as_bytes());
    assert_eq!(2, tokens.len());
    assert_eq!(b"cafe", tokens[0].as_slice());
    assert_eq!(b"latte", tokens[1].as_slice());
}

#[test]
fn fold_ascii_case_folding_helper() {
    let mut buf = [0u8; 64];
    assert_eq!(b"abc", fold(&mut buf, b"AbC"));
    assert_eq!(b"hello, world! 123", fold(&mut buf, b"Hello, WORLD! 123"));
    assert_eq!(b"", fold(&mut buf, b""));
    assert_eq!(b"cafe", fold(&mut buf, "CAFÉ".as_bytes()));
}
