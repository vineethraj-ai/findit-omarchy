//! M2-047: `from:` / `origin:` read recorded macOS metadata on real temp files.
#![cfg(target_os = "macos")]
use findit_core::index::Kind;
use findit_engine::{Engine, Options};
use findit_sys::provenance::{QUARANTINE, WHERE_FROMS, encode_where_froms};
use std::ffi::CString;
use std::sync::Arc;
use std::{fs, path::Path};

struct Running(Arc<Engine>);
impl Drop for Running {
    fn drop(&mut self) {
        self.0.destroy();
    }
}

fn set(path: &Path, name: &str, value: &[u8]) {
    let c_path = CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    let c_name = CString::new(name).unwrap();
    assert_eq!(findit_sys::xattr::set(&c_path, &c_name, value), 0, "{name}");
}

fn names(engine: &Engine, query: &str) -> (Vec<String>, u32) {
    let result = engine.query(query.as_bytes());
    let mut out: Vec<String> = (0..result.items.len())
        .map(|i| String::from_utf8_lossy(result.basename(i)).into_owned())
        .collect();
    out.sort();
    (out, result.filter_error)
}

#[test]
fn origin_filters_use_only_recorded_metadata() {
    let root = tempfile::tempdir().unwrap();
    let canonical = root.path().canonicalize().unwrap();
    let files = [
        "single.pdf",
        "ambiguous.pdf",
        "missing.pdf",
        "quarantine-only.pdf",
        "unreadable.pdf",
        "example-in-name.pdf",
    ];
    for name in files {
        fs::write(canonical.join(name), b"x").unwrap();
    }
    set(
        &canonical.join("single.pdf"),
        WHERE_FROMS,
        &encode_where_froms(&[
            "https://files.example.com/a.pdf",
            "https://files.example.com/",
        ]),
    );
    set(
        &canonical.join("ambiguous.pdf"),
        WHERE_FROMS,
        &encode_where_froms(&[
            "https://cdn.other.test/a.pdf",
            "https://www.example.com/page",
        ]),
    );
    // Quarantine names an agent, not a source: it must never imply a domain.
    set(
        &canonical.join("quarantine-only.pdf"),
        QUARANTINE,
        b"0083;65a1b2c3;Safari;F0A1B2C3-0000-4000-8000-0123456789AB",
    );
    set(
        &canonical.join("unreadable.pdf"),
        WHERE_FROMS,
        b"not a plist",
    );
    let running = Running(
        Engine::create(Options::new(vec![
            canonical.as_os_str().as_encoded_bytes().to_vec(),
        ]))
        .unwrap(),
    );
    let engine = &running.0;
    engine.wait_idle();
    engine.watcher.stop();

    assert_eq!(
        names(engine, "from:example.com"),
        (vec!["ambiguous.pdf".into(), "single.pdf".into()], 0)
    );
    assert_eq!(names(engine, "from:files.example.com").0, ["single.pdf"]);
    assert_eq!(names(engine, "from:other.test").0, ["ambiguous.pdf"]);
    // A file name or folder containing the domain is not origin metadata.
    assert!(
        !names(engine, "from:example.com")
            .0
            .contains(&"example-in-name.pdf".to_string())
    );
    assert_eq!(names(engine, "origin:ambiguous").0, ["ambiguous.pdf"]);
    assert_eq!(
        names(engine, "origin:known ext:pdf").0,
        ["ambiguous.pdf", "single.pdf"]
    );
    assert_eq!(
        names(engine, "origin:unknown ext:pdf").0,
        [
            "example-in-name.pdf",
            "missing.pdf",
            "quarantine-only.pdf",
            "unreadable.pdf"
        ]
    );
    assert_eq!(
        names(engine, "origin:quarantined").0,
        ["quarantine-only.pdf"]
    );
    assert_eq!(
        names(engine, "pdf !from:example.com").0,
        [
            "example-in-name.pdf",
            "missing.pdf",
            "quarantine-only.pdf",
            "unreadable.pdf"
        ]
    );
    // Hosts are bare domains; anything else is a filter error, never a guess.
    for bad in [
        "from:https://example.com",
        "from:example.com/path",
        "from:*.example.com",
        "from:",
        "origin:maybe",
    ] {
        assert_ne!(engine.query(bad.as_bytes()).filter_error, 0, "{bad}");
    }
    // Live: removing the attribute changes the answer without a rescan.
    let c_path = CString::new(canonical.join("single.pdf").as_os_str().as_encoded_bytes()).unwrap();
    let c_name = CString::new(WHERE_FROMS).unwrap();
    assert_eq!(findit_sys::xattr::remove(&c_path, &c_name), 0);
    assert_eq!(
        names(engine, "from:files.example.com").0,
        Vec::<String>::new()
    );
}

#[test]
fn provenance_reads_are_bounded_and_report_incomplete_results() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let path = root.as_os_str().as_encoded_bytes().to_vec();
    let running = Running(Engine::create(Options::new(vec![path.clone()])).unwrap());
    let engine = &running.0;
    engine.wait_idle();
    engine.watcher.stop();
    {
        let mut sh = engine.shared.lock().unwrap();
        let parent = sh.index.lookup_path(&path).unwrap();
        for id in 0..(findit_engine::search::PROVENANCE_READS_MAX + 10) {
            sh.index.add_record(
                parent,
                format!("synthetic-{id}.bin").as_bytes(),
                Kind::File,
                0,
                1,
                1,
            );
        }
    }
    let result = engine.query(b"origin:quarantined");
    assert!(result.items.is_empty());
    assert_ne!(
        result.filter_error, 0,
        "a query that stopped reading metadata must say it is incomplete"
    );
    // Narrowing the scope first keeps the read count within budget.
    let result = engine.query(b"synthetic-1.bin origin:unknown");
    assert_eq!(result.filter_error, 0);
}

/// rfrust L2: a downloaded file whose absolute path is over PATH_MAX (a deep
/// tree, M2-108) still answers `from:`/`origin:`; a path whose attributes
/// cannot be read reports `unreadable`, not `missing`.
#[test]
fn origin_filters_read_files_deeper_than_path_max() {
    use std::os::unix::ffi::OsStrExt;
    let root = tempfile::tempdir().unwrap();
    let canonical = root.path().canonicalize().unwrap();
    let hex: String = encode_where_froms(&["https://dl.example.com/deep.pdf"])
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let script = format!(
        "cd \"$1\" && i=0; while [ $i -lt 110 ]; do mkdir -p deeplevel && cd deeplevel || exit 1; i=$((i+1)); done; \
         echo x > deep-download.pdf && /usr/bin/xattr -wx {WHERE_FROMS} {hex} deep-download.pdf"
    );
    assert!(
        std::process::Command::new("/bin/sh")
            .args(["-c", &script, "sh"])
            .arg(&canonical)
            .status()
            .unwrap()
            .success()
    );
    let mut deep = canonical.as_os_str().as_bytes().to_vec();
    for _ in 0..110 {
        deep.extend_from_slice(b"/deeplevel");
    }
    deep.extend_from_slice(b"/deep-download.pdf");
    assert!(deep.len() > 1100);
    let p = findit_sys::provenance::read(&deep);
    assert_eq!(p.status(), "recorded");
    assert_eq!(p.hosts(), ["dl.example.com".to_string()]);
    let gone = [&deep[..deep.len() - 4], b".gone"].concat();
    assert_eq!(findit_sys::provenance::read(&gone).status(), "unreadable");
    assert_eq!(
        findit_sys::provenance::read(canonical.join("nope.pdf").as_os_str().as_bytes()).status(),
        "unreadable"
    );
    let running = Running(
        Engine::create(Options::new(vec![
            canonical.as_os_str().as_encoded_bytes().to_vec(),
        ]))
        .unwrap(),
    );
    let engine = &running.0;
    engine.wait_idle();
    assert_eq!(
        names(engine, "deep-download from:example.com"),
        (vec!["deep-download.pdf".to_string()], 0)
    );
    assert_eq!(
        names(engine, "deep-download origin:known"),
        (vec!["deep-download.pdf".to_string()], 0)
    );
    assert_eq!(names(engine, "deep-download origin:unknown").0.len(), 0);
}
