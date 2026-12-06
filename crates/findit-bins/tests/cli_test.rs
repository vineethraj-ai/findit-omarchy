//! `engine/tests/cli_test.zig`, preserving its four consumer-visible contracts.
#![forbid(unsafe_code)]
use serde_json::Value;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, SystemTime};

const FINDIT: &str = env!("CARGO_BIN_EXE_findit-cli");
struct Fixture {
    _temp: tempfile::TempDir,
    tree: PathBuf,
    support: PathBuf,
}
impl Fixture {
    fn new(files: &[(&str, &str)]) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let tree = base.join("data");
        let support = base.join("app_support");
        fs::create_dir_all(&tree).unwrap();
        fs::create_dir_all(&support).unwrap();
        for (name, body) in files {
            let path = tree.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, body).unwrap();
        }
        Self {
            _temp: temp,
            tree,
            support,
        }
    }
    fn index(&self, args: &[&str]) -> Output {
        Command::new(FINDIT)
            .args([
                "--index",
                "--root",
                self.tree.to_str().unwrap(),
                "--app-support",
                self.support.to_str().unwrap(),
            ])
            .args(args)
            .env("FINDIT_WALK_WORKERS", "1")
            .output()
            .unwrap()
    }
    fn user(&self, args: &[&str]) -> Output {
        Command::new(FINDIT)
            .args(["--app-support", self.support.to_str().unwrap()])
            .args(args)
            .env("FINDIT_APP_SUPPORT", &self.support)
            .env_remove("XDG_RUNTIME_DIR")
            .output()
            .unwrap()
    }
}
fn success(output: &Output) {
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
fn json(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap()
}
fn one_object(output: &Output) -> Value {
    assert!(!output.stdout.trim_ascii().contains(&b'\n'));
    let value = json(output);
    assert!(value.is_object());
    value
}
fn index_mtimes(support: &Path) -> BTreeMap<OsString, SystemTime> {
    fs::read_dir(support.join("index"))
        .unwrap()
        .map(Result::unwrap)
        .filter_map(|entry| {
            let meta = entry.metadata().unwrap();
            meta.is_file()
                .then(|| (entry.file_name(), meta.modified().unwrap()))
        })
        .collect()
}
#[test]
fn findit_read_only_top_hit_matches_index_run_and_index_mtime_unchanged() {
    let fixture = Fixture::new(&[
        (
            "AuthService.swift",
            "class AuthService {\n    func login() {}\n}\n",
        ),
        ("sub/AuthController.swift", "class AuthController {}\n"),
        ("UserRecord.swift", "struct UserRecord {}\n"),
        ("README.md", "# Authentication module\n"),
    ]);
    let indexed = fixture.index(&["-q", "AuthService"]);
    success(&indexed);
    let text = std::str::from_utf8(&indexed.stdout).unwrap();
    let expected = text.lines().next().unwrap();
    assert!(expected.ends_with("AuthService.swift"));
    let before = index_mtimes(&fixture.support);
    assert!(before.contains_key(&OsString::from("snapshot.fndt")));
    std::thread::sleep(Duration::from_millis(50));
    let user = fixture.user(&["AuthService"]);
    success(&user);
    assert_eq!(
        std::str::from_utf8(&user.stdout).unwrap().lines().next(),
        Some(expected)
    );
    assert_eq!(index_mtimes(&fixture.support), before);
}
#[test]
fn findit_snippets_flushes_its_json_to_stdout() {
    let fixture = Fixture::new(&[("fox.txt", "first line\nthe quick brown fox\nlast line\n")]);
    let fox = fixture.tree.join("fox.txt");
    let output = fixture.index(&[
        "--content",
        "snippets",
        fox.to_str().unwrap(),
        "content:fox",
    ]);
    success(&output);
    let snippets = json(&output);
    assert_eq!(snippets.as_array().unwrap().len(), 1);
    assert_eq!(snippets[0]["line"], 2);
    assert_eq!(snippets[0]["text"], "the quick brown fox");
}
#[test]
fn findit_format_json_is_one_object() {
    let fox = "fox line\n".repeat(24) + "fox ONLY_LAST_LINE_MARKER\n";
    let fixture = Fixture::new(&[
        (
            "AuthService.swift",
            "class AuthService {\n    func login() {}\n}\n",
        ),
        ("fox.txt", &fox),
    ]);
    fs::write(fixture.support.join("settings.json"),serde_json::to_vec(&serde_json::json!({"version":1,"roots":[{"path":"/ignored"}],"scopes":[{"name":"proj","path":fixture.tree,"extra":true},{"name":"","path":fixture.tree},{"path":"no-name"}],"snippets":["not-scopes"]})).unwrap()).unwrap();
    success(&fixture.index(&["--content", "-q", "AuthService"]));
    let output = fixture.user(&["--format", "json", "AuthService"]);
    success(&output);
    assert!(!output.stderr.windows(6).any(|w| w == b"# hits"));
    assert!(!output.stdout.windows(10).any(|w| w == b"func login"));
    assert!(!output.stdout.windows(5).any(|w| w == b"\"uid\""));
    let object = one_object(&output);
    assert_eq!(object["ok"], true);
    assert_eq!(object["exit"], 0);
    assert!(object["warning"].is_null());
    assert_eq!(object["filter_error"], 0);
    let hit = &object["items"][0];
    assert!(hit["path"].as_str().unwrap().ends_with("AuthService.swift"));
    assert_eq!(hit["title"], "AuthService.swift");
    assert_eq!(hit["kind"], "file");
    assert_eq!(hit["arg"], hit["path"]);
    assert!(hit.get("subtitle").is_some());
    assert!(hit.get("score").is_some());
    assert!(hit.get("snippet").is_none());
    let none = fixture.user(&["--format", "json", "definitely-not-a-file-zzzz"]);
    assert_eq!(none.status.code(), Some(1));
    assert!(!none.stderr.windows(6).any(|w| w == b"# hits"));
    let none = one_object(&none);
    assert_eq!(none["ok"], true);
    assert_eq!(none["exit"], 1);
    assert_eq!(none["items"], serde_json::json!([]));
    let alfred = fixture.user(&["--format", "alfred", "AuthService"]);
    success(&alfred);
    let alfred = one_object(&alfred);
    assert_eq!(alfred["items"][0]["path"], alfred["items"][0]["uid"]);
    assert_eq!(alfred["items"][0]["icon"]["type"], "fileicon");
    let status = fixture.user(&["status"]);
    success(&status);
    assert_eq!(json(&status)["scopes"], serde_json::json!(["proj"]));
    let scoped = fixture.user(&["--format", "json", "in:@proj AuthService"]);
    success(&scoped);
    let scoped = one_object(&scoped);
    assert_eq!(scoped["filter_error"], 0);
    assert!(
        scoped["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|hit| hit["title"] == "AuthService.swift")
    );
    let snippets = fixture.user(&["--format", "json", "--snippet", "content:fox"]);
    success(&snippets);
    assert!(
        !snippets
            .stdout
            .windows(21)
            .any(|w| w == b"ONLY_LAST_LINE_MARKER")
    );
    let snippets = one_object(&snippets);
    assert_eq!(
        snippets["items"][0]["snippet"].as_array().unwrap().len(),
        20
    );
    let plain = fixture.user(&["--snippet", "-q", "content:fox"]);
    success(&plain);
    assert!(!plain.stdout.contains(&b'{'));
    assert!(!plain.stdout.windows(9).any(|w| w == b"\"snippet\""));
    let fox = fixture.tree.join("fox.txt");
    let lines = fixture.user(&["snippets", fox.to_str().unwrap(), "content:fox"]);
    success(&lines);
    assert_eq!(json(&lines).as_array().unwrap().len(), 20);
    assert!(
        !lines
            .stdout
            .windows(21)
            .any(|w| w == b"ONLY_LAST_LINE_MARKER")
    );
}
#[test]
fn link_encoding_uses_percent20_and_does_not_launch_or_need_an_index() {
    for (args, expected) in [
        (
            vec!["link", "search", "ext:pdf", "tax"],
            "findit://search?q=ext%3Apdf%20tax\n",
        ),
        (
            vec!["link", "search", "a+b c"],
            "findit://search?q=a%2Bb%20c\n",
        ),
        (
            vec!["link", "open", "/tmp/My File.txt"],
            "findit://open?path=%2Ftmp%2FMy%20File.txt\n",
        ),
    ] {
        let output = Command::new(FINDIT)
            .args(args)
            .env("FINDIT_APP_SUPPORT", "/no/such/findit-app-support")
            .output()
            .unwrap();
        success(&output);
        assert_eq!(output.stdout, expected.as_bytes());
        assert!(!output.stdout.contains(&b'+'));
    }
    let missing = Command::new(FINDIT)
        .args(["link", "open"])
        .env("FINDIT_APP_SUPPORT", "/no/such/findit-app-support")
        .output()
        .unwrap();
    assert_eq!(missing.status.code(), Some(2));
}

const HELPER: &str = env!("CARGO_BIN_EXE_findit-helper");

/// M2-044: a host-extracted body supplied through the helper's `TEXT` command
/// answers `findit snippets` with the same passages and anchors as the
/// in-process engine and the shared golden fixture (also used by the Swift
/// encoder test and the MCP bridge test).
#[test]
fn findit_snippets_for_extracted_documents_match_the_shared_golden_fixture() {
    use std::io::{BufRead, BufReader, Write as _};
    use std::os::unix::fs::MetadataExt;
    use std::process::Stdio;
    let fixture = Fixture::new(&[("lease.docx", "PK raw package bytes")]);
    success(&fixture.index(&["-q", "lease"]));
    let docx = fixture.tree.join("lease.docx");
    let meta = fs::metadata(&docx).unwrap();
    let mtime = meta.mtime() * 1_000_000_000 + meta.mtime_nsec();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../findit-engine/tests/golden");
    let body = fs::read(fixtures.join("parity-lease.anchored")).unwrap();
    let expected = fs::read_to_string(fixtures.join("parity-lease.snippets.json")).unwrap();

    let mut helper = Command::new(HELPER)
        .args([
            "--app-support",
            fixture.support.to_str().unwrap(),
            "--content",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = helper.stdin.take().unwrap();
    let mut lines = BufReader::new(helper.stdout.take().unwrap()).lines();
    let mut next = || lines.next().unwrap().unwrap();
    while next() != "READY" {}
    let header = format!(
        "TEXT {mtime} {} {} {}\n",
        meta.len(),
        body.len(),
        docx.display()
    );
    stdin.write_all(header.as_bytes()).unwrap();
    stdin.write_all(&body).unwrap();
    stdin.flush().unwrap();
    loop {
        let line = next();
        if line == "OK text" {
            break;
        }
        assert!(line.starts_with("PDF "), "unexpected helper reply {line}");
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        stdin.write_all(b"STATUS\n").unwrap();
        let line = loop {
            let line = next();
            if line.starts_with("STATUS ") {
                break line;
            }
        };
        if line.contains("files=1 pending=0") {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "helper did not index: {line}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    stdin.write_all(b"QUIT\n").unwrap();
    drop(stdin);
    helper.wait().unwrap();

    let output = fixture.user(&["snippets", docx.to_str().unwrap(), "content:deposit"]);
    success(&output);
    assert_eq!(
        std::str::from_utf8(&output.stdout).unwrap().trim_end(),
        expected
    );
    // A changed file never shows the stored passage.
    fs::write(&docx, "PK changed package").unwrap();
    let stale = fixture.user(&["snippets", docx.to_str().unwrap(), "content:deposit"]);
    success(&stale);
    assert_eq!(std::str::from_utf8(&stale.stdout).unwrap().trim_end(), "[]");
}

/// M2-047: `findit origin` lists every recorded URL; nothing is inferred.
#[cfg(target_os = "macos")]
#[test]
fn findit_origin_reports_recorded_missing_and_ambiguous_metadata() {
    use findit_sys::provenance::{QUARANTINE, WHERE_FROMS, encode_where_froms};
    use std::ffi::CString;
    let fixture = Fixture::new(&[("a.pdf", "x"), ("b.pdf", "x"), ("c.pdf", "x")]);
    let set = |name: &str, key: &str, value: &[u8]| {
        let path = CString::new(fixture.tree.join(name).to_str().unwrap()).unwrap();
        let key = CString::new(key).unwrap();
        assert_eq!(findit_sys::xattr::set(&path, &key, value), 0);
    };
    set(
        "a.pdf",
        WHERE_FROMS,
        &encode_where_froms(&["https://dl.example.com/a.pdf"]),
    );
    set(
        "a.pdf",
        QUARANTINE,
        b"0083;65a1b2c3;Safari;F0A1B2C3-0000-4000-8000-0123456789AB",
    );
    set(
        "b.pdf",
        WHERE_FROMS,
        &encode_where_froms(&["https://x.test/b", "https://y.test/"]),
    );
    let paths =
        ["a.pdf", "b.pdf", "c.pdf"].map(|n| fixture.tree.join(n).to_str().unwrap().to_string());
    let output = Command::new(FINDIT)
        .arg("origin")
        .args(&paths)
        .output()
        .unwrap();
    success(&output);
    let rows: Vec<Value> = std::str::from_utf8(&output.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(rows[0]["status"], "recorded");
    assert_eq!(rows[0]["hosts"][0], "dl.example.com");
    assert_eq!(rows[0]["quarantine"]["agent"], "Safari");
    assert_eq!(rows[1]["status"], "ambiguous");
    assert_eq!(rows[1]["hosts"].as_array().unwrap().len(), 2);
    assert_eq!(rows[2]["status"], "missing");
    assert_eq!(rows[2]["urls"].as_array().unwrap().len(), 0);
    assert!(rows[2]["quarantine"].is_null());
}
