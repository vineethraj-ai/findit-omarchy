//! Port of `engine/tests/content_test.zig` and `engine/tests/content_readonly_test.zig`
//! (S2 `findit-store` level: `content.sqlite` + `semantic.sqlite` + `frecency.db`).

use std::fs;

use findit_core::index::{Index, Kind};
use findit_store::content::{self, FILTERS_ONLY_LIMIT, Snippet, Store as ContentStore};
use findit_store::semantic;

#[test]
fn content_index_temp_tree_skip_binary_prefix_over_cap_phrase_and_negation() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let root_str = root.to_string_lossy().into_owned();

    fs::create_dir_all(root.join("notes")).unwrap();
    let a_txt = format!("{root_str}/notes/a.txt");
    let b_md = format!("{root_str}/b.md");
    let c_log = format!("{root_str}/c.log");
    let big_txt = format!("{root_str}/big.txt");

    let mut big = vec![b'x'; 3000];
    big[100..106].copy_from_slice(b"needle");
    big[2000..2012].copy_from_slice(b"pastcaptoken");
    fs::write(
        &a_txt,
        b"line one\nthe Budget is tight\nneedle here on line 3\n",
    )
    .unwrap();
    fs::write(&b_md, b"hello world\nplain markdown\n").unwrap();
    fs::write(&c_log, b"nothing to see\n").unwrap();
    fs::write(&big_txt, &big).unwrap();

    let mut idx = Index::new();
    let root_id = idx.add_record(0, root_str.as_bytes(), Kind::Dir, 0, 0, 0);
    let notes_id = idx.add_record(root_id, b"notes", Kind::Dir, 0, 0, 0);
    let a_id = idx.add_record(notes_id, b"a.txt", Kind::File, 0, 50, 10);
    let b_id = idx.add_record(root_id, b"b.md", Kind::File, 0, 28, 10);
    let c_id = idx.add_record(root_id, b"c.log", Kind::File, 0, 15, 10);
    let big_id = idx.add_record(root_id, b"big.txt", Kind::File, 0, 3000, 10);

    let st = ContentStore::open(None, false, 1024).unwrap();
    assert!(st.in_memory);
    st.put_body(
        a_txt.as_bytes(),
        10,
        50,
        a_id,
        &fs::read(&a_txt).unwrap(),
        None,
    )
    .unwrap();
    st.put_body(
        b_md.as_bytes(),
        10,
        28,
        b_id,
        &fs::read(&b_md).unwrap(),
        None,
    )
    .unwrap();
    st.put_body(
        c_log.as_bytes(),
        10,
        15,
        c_id,
        &fs::read(&c_log).unwrap(),
        None,
    )
    .unwrap();
    st.put_body(big_txt.as_bytes(), 10, 3000, big_id, &big, None)
        .unwrap();
    assert_eq!(4, st.file_count());

    let hits = st
        .match_ids(&idx, &[b"needle"], true, FILTERS_ONLY_LIMIT, |_| true)
        .unwrap();
    assert_eq!(2, hits.len());
    assert!(hits.contains(&a_id) && hits.contains(&big_id));

    let late = st
        .match_ids(&idx, &[b"pastcaptoken"], true, FILTERS_ONLY_LIMIT, |_| true)
        .unwrap();
    assert!(late.is_empty());

    // Snippets on truncated big.txt include "body truncated"
    let js =
        content::snippets_json_for_path(&root.join("big.txt"), b"content:needle", 1024, 0).unwrap();
    let snips: Vec<Snippet> = serde_json::from_str(&js).unwrap();
    assert!(
        snips
            .iter()
            .any(|s| s.line == 0 && s.text.contains("body truncated"))
    );

    // Phrase match order
    let r3 = st
        .match_ids(&idx, &[b"hello world"], true, FILTERS_ONLY_LIMIT, |_| true)
        .unwrap();
    assert_eq!(vec![b_id], r3);
    let r4 = st
        .match_ids(&idx, &[b"world hello"], true, FILTERS_ONLY_LIMIT, |_| true)
        .unwrap();
    assert!(r4.is_empty());

    // Snippets on notes/a.txt
    let js_a =
        content::snippets_json_for_path(&root.join("notes/a.txt"), b"content:needle", 1024, 0)
            .unwrap();
    let snips_a: Vec<Snippet> = serde_json::from_str(&js_a).unwrap();
    assert_eq!(
        vec![Snippet {
            line: 3,
            col: 1,
            text: "needle here on line 3".to_string(),
            ..Default::default()
        }],
        snips_a
    );
}

#[test]
fn content_w3_fix_fold_terms_and_bodies_are_accent_folded_snippet_col_is_raw() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let root_str = root.to_string_lossy().into_owned();
    let cv_path = root.join("cv.txt");
    let plain_path = root.join("plain.txt");
    fs::write(
        &cv_path,
        "intro line\nle R\u{e9}sum\u{e9} de Stra\u{df}e\nna\u{ef}ve caf\u{e9} here\n",
    )
    .unwrap();
    fs::write(&plain_path, "resume of a naive cafe\n").unwrap();

    let mut idx = Index::new();
    let root_id = idx.add_record(0, root_str.as_bytes(), Kind::Dir, 0, 0, 0);
    let cv_id = idx.add_record(root_id, b"cv.txt", Kind::File, 0, 100, 10);
    let plain_id = idx.add_record(root_id, b"plain.txt", Kind::File, 0, 50, 10);

    let st = ContentStore::open(None, false, 0).unwrap();
    st.put_body(
        format!("{root_str}/cv.txt").as_bytes(),
        10,
        100,
        cv_id,
        &fs::read(&cv_path).unwrap(),
        None,
    )
    .unwrap();
    st.put_body(
        format!("{root_str}/plain.txt").as_bytes(),
        10,
        50,
        plain_id,
        &fs::read(&plain_path).unwrap(),
        None,
    )
    .unwrap();

    for (term, want_len) in [
        (&b"resume"[..], 2usize),
        (&b"naive"[..], 2),
        (&b"cafe"[..], 2),
        (&b"strasse"[..], 1),
        (&b"naive cafe"[..], 2),
        (&b"zzzz"[..], 0),
    ] {
        let hits = st
            .match_ids(&idx, &[term], true, FILTERS_ONLY_LIMIT, |_| true)
            .unwrap();
        assert_eq!(want_len, hits.len());
    }

    let js =
        content::snippets_json_for_path(&cv_path, b"content:strasse content:naive", 0, 0).unwrap();
    let snips: Vec<Snippet> = serde_json::from_str(&js).unwrap();
    assert_eq!(2, snips.len());
    assert_eq!(2, snips[0].line);
    assert_eq!(("le R\u{e9}sum\u{e9} de ".len() + 1) as u32, snips[0].col);
    assert_eq!("le R\u{e9}sum\u{e9} de Stra\u{df}e", snips[0].text);
    assert_eq!(3, snips[1].line);
    assert_eq!(1, snips[1].col);
}

#[test]
fn content_p1_4_id_cap_counts_survivors_and_forget_subtree_preserves_siblings() {
    let mut idx = Index::new();
    let root_id = idx.add_record(0, b"/fx", Kind::Dir, 0, 0, 0);
    let bulk_id = idx.add_record(root_id, b"bulk", Kind::Dir, 0, 0, 0);
    let docs_id = idx.add_record(root_id, b"docs", Kind::Dir, 0, 0, 0);
    let notes_id = idx.add_record(root_id, b"notes", Kind::Dir, 0, 0, 0);
    let notes_old_id = idx.add_record(root_id, b"notes-old", Kind::Dir, 0, 0, 0);
    let notes0_id = idx.add_record(root_id, b"notes0", Kind::Dir, 0, 0, 0);

    let st = ContentStore::open(None, false, 0).unwrap();
    for i in 0..250 {
        let name = format!("{i:04}.txt");
        let id = idx.add_record(bulk_id, name.as_bytes(), Kind::File, 0, 7, 10);
        let p = format!("/fx/bulk/{name}");
        st.put_body(p.as_bytes(), 10, 7, id, b"budget\n", None)
            .unwrap();
    }
    let mut long_pad = vec![b'q'; 8192];
    long_pad[..7].copy_from_slice(b"budget\n");
    let mut md_ids = Vec::new();
    for i in 0..3 {
        let name = format!("r{i}.md");
        let id = idx.add_record(docs_id, name.as_bytes(), Kind::File, 0, 8192, 10);
        md_ids.push(id);
        let p = format!("/fx/docs/{name}");
        st.put_body(p.as_bytes(), 10, 8192, id, &long_pad, None)
            .unwrap();
    }

    // Filter predicate keeps only .md files: all 3 survive despite ranking past 200
    let survivors = st
        .match_ids(&idx, &[b"budget"], true, FILTERS_ONLY_LIMIT, |id| {
            idx.name_of(id).ends_with(b".md")
        })
        .unwrap();
    assert_eq!(md_ids, survivors);

    // Subtree forget test (`notes/` vs `notes-old/` and `notes0/`)
    let n_q = idx.add_record(notes_id, b"q.txt", Kind::File, 0, 20, 10);
    let no_k = idx.add_record(notes_old_id, b"keep.txt", Kind::File, 0, 20, 10);
    let n0_k = idx.add_record(notes0_id, b"keep.txt", Kind::File, 0, 20, 10);
    st.put_body(b"/fx/notes/q.txt", 10, 20, n_q, b"quokka inside\n", None)
        .unwrap();
    st.put_body(
        b"/fx/notes-old/keep.txt",
        10,
        20,
        no_k,
        b"quokka old\n",
        None,
    )
    .unwrap();
    st.put_body(b"/fx/notes0/keep.txt", 10, 20, n0_k, b"quokka zero\n", None)
        .unwrap();

    st.forget_path(b"/fx/notes", None).unwrap();
    let quokka_hits = st
        .match_ids(&idx, &[b"quokka"], true, FILTERS_ONLY_LIMIT, |_| true)
        .unwrap();
    assert_eq!(2, quokka_hits.len());
    assert!(quokka_hits.contains(&no_k) && quokka_hits.contains(&n0_k));
    assert!(!quokka_hits.contains(&n_q));
}

#[test]
fn content_read_only_opens_without_writing_and_logs_deltas() {
    let tmp = tempfile::tempdir().unwrap();
    let support = tmp.path().join("AppSupport");
    let mut idx = Index::new();
    let root_id = idx.add_record(0, b"/fx", Kind::Dir, 0, 0, 0);
    let a_id = idx.add_record(root_id, b"a.txt", Kind::File, 0, 20, 10);

    {
        let st = ContentStore::open(Some(&support), true, 0).unwrap();
        assert!(!st.in_memory);
        st.put_body(
            b"/fx/a.txt",
            10,
            20,
            a_id,
            b"frecency ranks recents\n",
            None,
        )
        .unwrap();
    }

    let db_path = support.join("index/content.sqlite");
    let before_meta = fs::metadata(&db_path).unwrap();

    {
        let ro = ContentStore::open_read_only(&support).unwrap();
        assert!(ro.read_only);
        assert_eq!(1, ro.file_count());
        let hits = ro
            .match_ids(&idx, &[b"frecency"], true, FILTERS_ONLY_LIMIT, |_| true)
            .unwrap();
        assert_eq!(vec![a_id], hits);

        ro.append_delta_log(b'+', b"/fx/live.txt");
    }

    let after_meta = fs::metadata(&db_path).unwrap();
    assert_eq!(before_meta.len(), after_meta.len());
    assert_eq!(
        before_meta.modified().unwrap(),
        after_meta.modified().unwrap()
    );

    let delta_log = fs::read_to_string(support.join("index/content-delta.log")).unwrap();
    assert_eq!("+/fx/live.txt\n", delta_log);
}

#[test]
fn content_p1_8_lossy_utf8_and_p2_16_snippet_window() {
    assert_eq!(
        "caf\u{e9} \u{4e2d}\u{6587}",
        content::lossy_utf8("caf\u{e9} \u{4e2d}\u{6587}".as_bytes())
    );
    assert_eq!("a\u{fffd}b\u{fffd}", content::lossy_utf8(b"a\xffb\xc3"));

    let mut line = vec![b'x'; 4000];
    line[2000..2006].copy_from_slice(b"needle");
    let (start, end) = content::snippet_window(&line, 2000);
    assert_eq!(content::SNIPPET_TEXT_MAX, end - start);
    assert!(start <= 2000 && 2006 <= end);

    let mut uni = "\u{4e2d}".repeat(1000).into_bytes();
    uni[1500..1506].copy_from_slice(b"needle");
    let (us, ue) = content::snippet_window(&uni, 1500);
    assert!(std::str::from_utf8(&uni[us..ue]).is_ok());

    let _ = semantic::is_available();
}

/// C-1: the cases shared with the Swift port (`SecretPatterns`, run by
/// `SecretPatternParityTests`): `redact_secrets` changes the text exactly when
/// the case says it holds a secret.
#[test]
fn shared_secret_cases_match_redaction() {
    let path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/secret-cases.json");
    let doc: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    let cases = doc["cases"].as_array().unwrap();
    assert!(cases.len() >= 20);
    for case in cases {
        let text: String = if let Some(s) = case["text"].as_str() {
            s.to_owned()
        } else {
            case["parts"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| p.as_str().unwrap())
                .collect()
        };
        let mut buf = text.as_bytes().to_vec();
        content::redact_secrets(&mut buf);
        assert_eq!(
            buf != text.as_bytes(),
            case["secret"].as_bool().unwrap(),
            "{text:?} -> {:?}",
            String::from_utf8_lossy(&buf)
        );
    }
}
