use findit_engine::{Engine, Options, log};
use std::sync::{Arc, Mutex};

#[test]
fn regex_step_cap_reports_length_without_query_text() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    std::fs::write(root.join(format!("{}b.txt", "a".repeat(64))), b"fixture").unwrap();
    let mut options = Options::new(vec![root.as_os_str().as_encoded_bytes().to_vec()]);
    options.index_tags = false;
    let engine = Engine::create(options).unwrap();
    engine.wait_idle();
    let lines = Arc::new(Mutex::new(Vec::new()));
    let capture = lines.clone();
    log::set_sink(Some(Box::new(move |_, line| {
        if line.contains("step cap") {
            capture.lock().unwrap().push(line.to_string());
        }
    })));
    let pattern = "(a+)+$|private_query_token";
    let result = engine.query(format!("re:{pattern}").as_bytes());
    log::set_sink(None);
    engine.destroy();
    let lines = lines.lock().unwrap();
    assert_ne!(result.filter_error, 0);
    assert_eq!(lines.len(), 1);
    assert!(!lines[0].contains("private_query_token"));
    assert!(!lines[0].contains(pattern));
    assert!(lines[0].contains(&pattern.len().to_string()));
}
