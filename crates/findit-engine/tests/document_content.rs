//! Extracted package bodies use the same query/index path as PDF text, never ZIP bytes.
use findit_engine::{Engine, Options};
use std::{fs, sync::Arc};

struct Running(Arc<Engine>);
impl Drop for Running {
    fn drop(&mut self) {
        self.0.destroy();
    }
}

#[test]
fn office_bodies_are_host_extracted_and_removed_with_the_source() {
    let root = tempfile::tempdir().unwrap();
    let canonical = root.path().canonicalize().unwrap();
    // M2-041: every host-extracted format, including EPUB/ODS/ODP and the
    // M2-042 system-importer / iWork-preview formats.
    let exts = [
        "docx",
        "odt",
        "xlsx",
        "pptx",
        "epub",
        "ods",
        "odp",
        "pdf",
        "rtf",
        "doc",
        "webarchive",
        "pages",
        "numbers",
        "key",
        // M2 fixapp: RFC 822 mail is host-extracted like the formats above.
        "eml",
    ];
    let paths: Vec<_> = exts
        .iter()
        .map(|ext| {
            let path = canonical.join(format!("example.{ext}"));
            fs::write(&path, b"rawpackageneedle").unwrap();
            path
        })
        .collect();
    let mut options = Options::new(vec![canonical.as_os_str().as_encoded_bytes().to_vec()]);
    options.index_content = true;
    let running = Running(Engine::create(options).unwrap());
    let engine = &running.0;
    engine.wait_idle();
    engine.watcher.stop();
    assert!(engine.query(b"content:rawpackageneedle").items.is_empty());
    let content = engine.shared.lock().unwrap().content.clone().unwrap();
    for path in &paths {
        content.enqueue_text(
            path.as_os_str().as_encoded_bytes(),
            0,
            16,
            "Café renewaldocumentneedle".as_bytes(),
        );
    }
    engine.wait_idle();
    // `.key` is also the private-key suffix; the secret-name rule wins, so a
    // Keynote file is never content-indexed (documented in R2_DOCUMENTS.md).
    assert_eq!(
        engine.query(b"content:renewaldocumentneedle").items.len(),
        exts.len() - 1
    );
    assert!(
        engine
            .query(b"content:renewaldocumentneedle ext:key")
            .items
            .is_empty()
    );
    for ext in ["docx", "epub", "ods", "odp"] {
        let q = format!("content:cafe ext:{ext}");
        assert_eq!(engine.query(q.as_bytes()).items.len(), 1, "{ext}");
    }
    assert!(engine.query(b"content:rawpackageneedle").items.is_empty());
    for path in &paths {
        fs::remove_file(path).unwrap();
        content.on_removed(path.as_os_str().as_encoded_bytes());
    }
    engine.wait_idle();
    assert!(
        engine
            .query(b"content:renewaldocumentneedle")
            .items
            .is_empty()
    );
}

fn stamp(path: &std::path::Path) -> (i64, u64) {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::metadata(path).unwrap();
    (meta.mtime() * 1_000_000_000 + meta.mtime_nsec(), meta.len())
}

fn snippets(engine: &Engine, path: &std::path::Path, query: &str) -> String {
    let id = engine
        .shared
        .lock()
        .unwrap()
        .index
        .lookup_path(path.as_os_str().as_encoded_bytes())
        .unwrap();
    engine.content_snippets_json(id, query.as_bytes()).unwrap()
}

fn anchored(
    coverage: &str,
    truncated: bool,
    segments: &[(&str, Option<u32>, &str, &str)],
) -> Vec<u8> {
    let header = serde_json::json!({
        "v": 1, "truncated": truncated, "coverage": coverage,
        "segments": segments.iter().map(|(l, p, k, text)| {
            let mut s = serde_json::json!({"l": l, "k": k, "n": text.len()});
            if let Some(p) = p { s["p"] = (*p).into(); }
            s
        }).collect::<Vec<_>>()
    });
    let mut body = findit_store::content::ANCHORED_MAGIC.to_vec();
    body.extend_from_slice(header.to_string().as_bytes());
    body.push(b'\n');
    body.extend_from_slice(
        segments
            .iter()
            .map(|s| s.3)
            .collect::<Vec<_>>()
            .join("\n")
            .as_bytes(),
    );
    body
}

/// M2-044: the engine stores host-extracted text with anchors, so the FFI,
/// `findit snippets` and MCP read the same passages and locations.
#[test]
fn anchored_extracted_snippets_keep_anchors_pages_origin_and_freshness() {
    let root = tempfile::tempdir().unwrap();
    let canonical = root.path().canonicalize().unwrap();
    let pdf = canonical.join("scan.pdf");
    let docx = canonical.join("lease.docx");
    fs::write(&pdf, b"%PDF-raw").unwrap();
    fs::write(&docx, b"PK-raw").unwrap();
    let mut options = Options::new(vec![canonical.as_os_str().as_encoded_bytes().to_vec()]);
    options.index_content = true;
    let running = Running(Engine::create(options).unwrap());
    let engine = &running.0;
    engine.wait_idle();
    engine.watcher.stop();
    let content = engine.shared.lock().unwrap().content.clone().unwrap();

    let (mtime, size) = stamp(&pdf);
    let body = anchored(
        "PDF text layer; OCR pages are unverified.",
        false,
        &[
            ("Page 1", Some(1), "text", "Invoice total due"),
            (
                "Page 2 (recognized text, unverified)",
                Some(2),
                "ocr",
                "Scanned total 4,210.00\nsecond line",
            ),
            (
                "Page 2, table 1 (detected layout, unverified)",
                Some(2),
                "table",
                "| Item | Total |\n| Rent | 900 |",
            ),
            (
                "Page 1, annotation 1 (Note, not body text)",
                Some(1),
                "annotation",
                "Reviewer: total looks wrong",
            ),
        ],
    );
    content.enqueue_text(pdf.as_os_str().as_encoded_bytes(), mtime, size, &body);
    let (mtime, size) = stamp(&docx);
    let golden = fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/golden/parity-lease.anchored"
    ))
    .unwrap();
    content.enqueue_text(docx.as_os_str().as_encoded_bytes(), mtime, size, &golden);
    engine.wait_idle();

    // The header and labels are not document text.
    assert!(engine.query(b"content:FINDIT-ANCHORED").items.is_empty());
    assert!(engine.query(b"content:unverified").items.is_empty());
    assert_eq!(engine.query(b"content:4,210").items.len(), 1);

    let json: serde_json::Value =
        serde_json::from_str(&snippets(engine, &pdf, "content:total")).unwrap();
    let rows = json.as_array().unwrap();
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[0]["anchor"], "Page 1");
    assert_eq!(rows[0]["page"], 1);
    assert!(rows[0].get("origin").is_none() && rows[0].get("unverified").is_none());
    assert_eq!(rows[1]["origin"], "ocr");
    assert_eq!(rows[1]["unverified"], true);
    assert_eq!(rows[1]["page"], 2);
    assert_eq!(rows[1]["text"], "Scanned total 4,210.00");
    assert_eq!(rows[2]["origin"], "table");
    assert_eq!(rows[2]["unverified"], true);
    assert_eq!(rows[3]["origin"], "annotation");
    assert!(
        rows[3].get("unverified").is_none(),
        "an annotation is reported separately, not a value"
    );
    assert_eq!(
        rows[3]["anchor"],
        "Page 1, annotation 1 (Note, not body text)"
    );

    // Golden parity fixture shared with the Swift encoder, CLI and MCP tests.
    let expected = fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/golden/parity-lease.snippets.json"
    ))
    .unwrap();
    assert_eq!(snippets(engine, &docx, "content:deposit"), expected);

    // Freshness: a changed document never shows the old passage.
    fs::write(&docx, b"PK-raw-changed").unwrap();
    assert_eq!(snippets(engine, &docx, "content:deposit"), "[]");
    // Removal forgets stored text.
    content.on_removed(pdf.as_os_str().as_encoded_bytes());
    engine.wait_idle();
    fs::write(&pdf, b"%PDF-raw").unwrap();
    let _ = fs::File::options()
        .write(true)
        .open(&pdf)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_nanos(mtime as u64));
    assert_eq!(snippets(engine, &pdf, "content:total"), "[]");
}

#[test]
fn anchored_payload_truncation_and_invalid_headers_are_explicit() {
    use findit_store::content::{AnchorHeader, parse_anchored};
    // Lengths that do not describe the text: indexed as text, no anchors.
    let mut bad = findit_store::content::ANCHORED_MAGIC.to_vec();
    bad.extend_from_slice(br#"{"v":1,"segments":[{"l":"Paragraph 1","n":99}]}"#);
    bad.extend_from_slice(b"\nshort");
    let (header, text) = parse_anchored(&bad).unwrap();
    assert!(header.is_none());
    assert_eq!(text, b"short");
    let mut unknown = findit_store::content::ANCHORED_MAGIC.to_vec();
    unknown.extend_from_slice(br#"{"v":1,"segments":[{"l":"P","k":"guess","n":1}]}"#);
    unknown.extend_from_slice(b"\nx");
    assert!(parse_anchored(&unknown).unwrap().0.is_none());
    assert!(parse_anchored(b"plain body").is_none());

    let body = anchored(
        "c",
        false,
        &[
            ("Paragraph 1", None, "text", "aaaa"),
            ("Paragraph 2", None, "text", "bbbb"),
        ],
    );
    let (header, text) = parse_anchored(&body).unwrap();
    let mut header: AnchorHeader = header.unwrap();
    let kept = header.cap_to(text, 7);
    assert_eq!(kept, 7);
    assert!(header.truncated);
    assert_eq!(header.segments.len(), 2);
    assert_eq!(header.segments[1].len, 2);
    let terms = vec![b"bb".to_vec()];
    let out = findit_store::content::extracted_snippets(&text[..kept], &header, &terms);
    assert_eq!(out.len(), 2);
    assert_eq!(out[0].anchor.as_deref(), Some("Paragraph 2"));
    assert_eq!(out[1].text, "body truncated");
}
