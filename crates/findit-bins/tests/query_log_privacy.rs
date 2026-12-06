use std::process::Command;
const FINDIT: &str = env!("CARGO_BIN_EXE_findit-cli");

#[test]
fn diagnostic_stderr_never_echoes_filter_values_or_rejected_urls() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("fixture");
    let support = temp.path().join("support");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("note.txt"), "fixture").unwrap();
    let run = |args: &[&str]| {
        Command::new(FINDIT)
            .arg("--app-support")
            .arg(&support)
            .args(args)
            .env_remove("XDG_RUNTIME_DIR")
            .output()
            .unwrap()
    };
    let indexed = run(&[
        "--index",
        "--root",
        root.to_str().unwrap(),
        "--json",
        "--",
        "note",
    ]);
    assert!(indexed.status.success());
    let bad_filter = run(&["--json", "--", "size:private_query_token"]);
    let stderr = String::from_utf8_lossy(&bad_filter.stderr);
    assert!(stderr.contains("warning"));
    assert!(!stderr.contains("private_query_token"));
    let bad_url = run(&["--url", "findit://unknown?q=private_query_token"]);
    assert_eq!(bad_url.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&bad_url.stderr);
    assert!(stderr.contains("bad --url"));
    assert!(!stderr.contains("private_query_token"));
}
