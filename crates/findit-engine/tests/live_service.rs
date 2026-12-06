//! M2-090: live shared-index service — a real engine over a fixture tree,
//! served on a Unix socket, exercised by concurrent clients.
use findit_engine::live_service::{self, Limits, MAX_CLIENTS};
use findit_engine::{Engine, Options};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

struct Fixture {
    _temp: tempfile::TempDir,
    tree: PathBuf,
    sock_dir: PathBuf,
    engine: Arc<Engine>,
}

impl Fixture {
    fn new() -> Self {
        Self::with(&[])
    }
    fn with(extra: &[(&str, &str)]) -> Self {
        // Short base path: sun_path holds 103 bytes.
        let temp = tempfile::Builder::new()
            .prefix("fl")
            .tempdir_in("/tmp")
            .unwrap();
        let base = temp.path().canonicalize().unwrap();
        let tree = base.join("t");
        for (name, body) in [
            (
                "alpha/report-alpha.txt",
                "alpha budget line\nsecond ghp_TOKENVALUE line\n",
            ),
            ("beta/report-beta.txt", "beta budget\n"),
            ("beta/id_rsa", "PRIVATE\n"),
            ("beta/prod.env", "KEY=1\n"),
            ("beta/notes.md", "budget notes\n"),
        ]
        .into_iter()
        .chain(extra.iter().copied())
        {
            let path = tree.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
        let mut options = Options::new(vec![tree.to_string_lossy().into_owned().into_bytes()]);
        options.max_results = 10;
        options.index_tags = false;
        let engine = Engine::create(options).unwrap();
        engine.wait_idle();
        let sock_dir = base.join("s");
        Self {
            _temp: temp,
            tree,
            sock_dir,
            engine,
        }
    }
    fn sock(&self) -> PathBuf {
        self.sock_dir.join("live.sock")
    }
    fn start(&self) {
        live_service::start(&self.engine, &self.sock()).unwrap();
    }
    /// The owner turned `FinditLiveIndexPreviews` on.
    fn start_with_previews(&self) {
        let options = live_service::ServiceOptions {
            preview_text: true,
            ..Default::default()
        };
        live_service::start_with_options(&self.engine, &self.sock(), options).unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.engine.destroy();
    }
}

struct Client {
    writer: UnixStream,
    reader: BufReader<UnixStream>,
}

impl Client {
    fn connect(path: &Path) -> Self {
        let stream = UnixStream::connect(path).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        Self {
            writer: stream.try_clone().unwrap(),
            reader: BufReader::new(stream),
        }
    }
    fn send(&mut self, value: &Value) {
        let mut line = serde_json::to_vec(value).unwrap();
        line.push(b'\n');
        self.writer.write_all(&line).unwrap();
    }
    fn recv(&mut self) -> Option<Value> {
        let mut line = String::new();
        match self.reader.read_line(&mut line) {
            Ok(0) | Err(_) => None,
            Ok(_) => Some(serde_json::from_str(&line).unwrap()),
        }
    }
    fn call(&mut self, value: Value) -> Value {
        self.send(&value);
        self.recv().expect("reply")
    }
}

fn paths(reply: &Value) -> Vec<String> {
    reply["hits"]
        .as_array()
        .unwrap_or_else(|| panic!("no hits in {reply}"))
        .iter()
        .map(|h| h["path"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn permission_bits_directory_0700_socket_0600() {
    let f = Fixture::new();
    std::fs::create_dir_all(&f.sock_dir).unwrap();
    std::fs::set_permissions(&f.sock_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    f.start();
    let dir = std::fs::metadata(&f.sock_dir).unwrap();
    assert_eq!(dir.permissions().mode() & 0o777, 0o700);
    let sock = std::fs::symlink_metadata(f.sock()).unwrap();
    assert!(sock.file_type().is_socket());
    assert_eq!(sock.permissions().mode() & 0o777, 0o600);
    // No temporary bind name is left behind.
    let names: Vec<_> = std::fs::read_dir(&f.sock_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, vec![std::ffi::OsString::from("live.sock")]);
}

#[test]
fn version_negotiation_and_tolerated_fields() {
    let f = Fixture::new();
    f.start();
    let mut c = Client::connect(&f.sock());
    let hello =
        c.call(json!({"version":1,"minor":7,"id":1,"method":"hello","future_field":{"x":1}}));
    assert_eq!(hello["protocol"]["major"], 1);
    assert_eq!(hello["read_only"], true);
    assert_eq!(hello["ignored_fields"], json!(["future_field"]));
    assert_eq!(hello["freshness"]["source"], "live");
    let v2 = c.call(json!({"version":2,"id":2,"method":"hello"}));
    assert_eq!(v2["error"], "unsupported_version");
    assert_eq!(v2["supported_versions"], json!([1]));
    let missing = c.call(json!({"id":3,"method":"hello"}));
    assert_eq!(missing["error"], "invalid_request");
    let bad_type = c.call(json!({"version":1,"id":4,"method":"search","query":5}));
    assert_eq!(bad_type["error"], "invalid_request");
    let unknown = c.call(json!({"version":1,"id":5,"method":"refresh"}));
    assert_eq!(unknown["error"], "unsupported_request");
    let replay = c.call(json!({"version":1,"id":5,"method":"hello"}));
    assert_eq!(replay["error"], "nonincreasing_id");
    let garbage = {
        c.writer.write_all(b"not json\n").unwrap();
        c.recv().unwrap()
    };
    assert_eq!(garbage["error"], "invalid_request");
    // The connection survives protocol errors.
    let status = c.call(json!({"version":1,"id":9,"method":"status"}));
    assert_eq!(status["state"], "ready");
    assert!(status["freshness"]["generation"].is_u64());
    assert!(status["freshness"]["last_fsevent_ms"].is_u64());
    assert_eq!(status["freshness"]["scanning"], false);
    // rfrust L4: the snapshot `findit status` keys.
    assert_eq!(status["content_index"], "unavailable", "{status}");
    assert_eq!(status["offline"], json!([]));
    assert_eq!(status["unreadable_dirs"], 0);
    assert_eq!(status["unreadable_sample"], json!([]));
}

#[test]
fn search_scope_sensitivity_and_budget() {
    let f = Fixture::new();
    f.start();
    let mut c = Client::connect(&f.sock());
    let all = c.call(json!({"version":1,"id":1,"method":"search","query":"report","limit":50}));
    assert_eq!(paths(&all).len(), 2, "{all}");
    assert!(all["freshness"]["generation"].is_u64());
    // A request limit above the app's max_results (10) is honoured, not capped.
    let alpha = f.tree.join("alpha");
    let scoped = c.call(
        json!({"version":1,"id":2,"method":"search","query":"report",
        "roots":[alpha.to_str().unwrap()]}),
    );
    let scoped = paths(&scoped);
    assert_eq!(scoped.len(), 1);
    assert!(scoped[0].ends_with("report-alpha.txt"));
    // The app's own UI scope does not leak into client requests and survives them.
    findit_engine::search::set_scope(
        &f.engine,
        Some(f.tree.join("beta").to_str().unwrap().as_bytes()),
    );
    let unscoped = c.call(json!({"version":1,"id":3,"method":"search","query":"report"}));
    assert_eq!(paths(&unscoped).len(), 2);
    assert_eq!(
        f.engine.query(b"report").items.len(),
        1,
        "UI scope restored"
    );
    findit_engine::search::set_scope(&f.engine, None);
    let missing_root = c.call(json!({"version":1,"id":4,"method":"search","query":"report","roots":["/definitely/not/here"]}));
    assert_eq!(missing_root["error"], "invalid_root");
    let relative =
        c.call(json!({"version":1,"id":5,"method":"search","query":"report","roots":["alpha"]}));
    assert_eq!(relative["error"], "invalid_request");
    let outside =
        c.call(json!({"version":1,"id":6,"method":"search","query":"report","roots":["/usr"]}));
    assert_eq!(paths(&outside).len(), 0);
    let secrets = c.call(json!({"version":1,"id":7,"method":"search","query":"path:beta"}));
    let secrets = paths(&secrets);
    assert!(secrets.iter().any(|p| p.ends_with("id_rsa")), "{secrets:?}");
    let filtered = c.call(
        json!({"version":1,"id":8,"method":"search","query":"path:beta","exclude_sensitive":true}),
    );
    assert!(
        filtered["omitted_sensitive"].as_u64().unwrap() >= 2,
        "{filtered}"
    );
    assert!(
        paths(&filtered)
            .iter()
            .all(|p| !p.ends_with("id_rsa") && !p.ends_with(".env"))
    );
    let tight =
        c.call(json!({"version":1,"id":9,"method":"search","query":"report","max_bytes":1024}));
    assert!(tight["hits"].as_array().unwrap().len() <= 2);
    let size: usize = tight["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h.to_string().len() + 1)
        .sum();
    assert!(size <= 1024);
    let budget =
        c.call(json!({"version":1,"id":10,"method":"search","query":"report","max_bytes":10}));
    assert_eq!(budget["error"], "invalid_budget");
    let limit =
        c.call(json!({"version":1,"id":11,"method":"search","query":"report","limit":1001}));
    assert_eq!(limit["error"], "invalid_query_or_limit");
}

#[test]
fn snippets_and_preview_respect_scope_and_secrets() {
    let f = Fixture::new();
    f.start_with_previews();
    let mut c = Client::connect(&f.sock());
    let alpha = f.tree.join("alpha/report-alpha.txt");
    let preview =
        c.call(json!({"version":1,"id":1,"method":"preview_text","path":alpha.to_str().unwrap()}));
    let text = preview["text"]
        .as_str()
        .unwrap_or_else(|| panic!("{preview}"));
    assert!(text.contains("alpha budget line"));
    assert!(!text.contains("ghp_TOKENVALUE"), "redacted: {text}");
    assert_eq!(preview["origin"], "file");
    let short = c.call(json!({"version":1,"id":2,"method":"preview_text","path":alpha.to_str().unwrap(),"max_bytes":5}));
    assert_eq!(short["text"], "alpha");
    assert_eq!(short["truncated"], true);
    let secret = f.tree.join("beta/id_rsa");
    let refused =
        c.call(json!({"version":1,"id":3,"method":"preview_text","path":secret.to_str().unwrap()}));
    assert_eq!(refused["error"], "sensitive");
    let refused = c.call(json!({"version":1,"id":4,"method":"snippets","path":secret.to_str().unwrap(),"query":"PRIVATE"}));
    assert_eq!(refused["error"], "sensitive");
    let scoped = c.call(json!({"version":1,"id":5,"method":"snippets","path":alpha.to_str().unwrap(),"query":"budget",
        "roots":[f.tree.join("beta").to_str().unwrap()]}));
    assert_eq!(scoped["error"], "out_of_scope");
    let snippets = c.call(json!({"version":1,"id":6,"method":"snippets","path":alpha.to_str().unwrap(),"query":"budget"}));
    let rows = snippets["snippets"]
        .as_array()
        .unwrap_or_else(|| panic!("{snippets}"));
    assert!(!rows.is_empty());
    assert!(rows[0]["text"].as_str().unwrap().contains("budget"));
    let traversal =
        c.call(json!({"version":1,"id":7,"method":"preview_text","path":"relative/../x"}));
    assert_eq!(traversal["error"], "invalid_path");
}

/// rfrust item 5: raw file text is off unless the owner enables it; search
/// and snippets stay on. `hello` says which.
#[test]
fn preview_text_is_off_by_default_and_snippets_stay_on() {
    let f = Fixture::new();
    f.start();
    let mut c = Client::connect(&f.sock());
    let hello = c.call(json!({"version":1,"id":1,"method":"hello"}));
    assert_eq!(hello["preview_text"], false);
    let methods: Vec<&str> = hello["methods"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m.as_str())
        .collect();
    assert!(!methods.contains(&"preview_text"), "{methods:?}");
    assert!(methods.contains(&"snippets") && methods.contains(&"search"));
    let alpha = f.tree.join("alpha/report-alpha.txt");
    let refused =
        c.call(json!({"version":1,"id":2,"method":"preview_text","path":alpha.to_str().unwrap()}));
    assert_eq!(refused["error"], "disabled", "{refused}");
    assert!(refused.get("text").is_none());
    let snippets = c.call(json!({"version":1,"id":3,"method":"snippets","path":alpha.to_str().unwrap(),"query":"budget"}));
    assert!(
        !snippets["snippets"].as_array().unwrap().is_empty(),
        "{snippets}"
    );
    drop(c);
    // Restarted with previews on (the C ABI options form).
    let arg = format!(
        "{{\"socket\":{},\"preview_text\":true}}",
        json!(f.sock().to_str().unwrap())
    );
    let (path, options) =
        live_service::ServiceOptions::parse_start_argument(arg.as_bytes()).unwrap();
    assert_eq!(path, f.sock());
    assert!(options.preview_text);
    live_service::start_with_options(&f.engine, &path, options).unwrap();
    let mut c = Client::connect(&f.sock());
    let hello = c.call(json!({"version":1,"id":4,"method":"hello"}));
    assert_eq!(hello["preview_text"], true);
    let preview =
        c.call(json!({"version":1,"id":5,"method":"preview_text","path":alpha.to_str().unwrap()}));
    assert!(
        preview["text"]
            .as_str()
            .unwrap()
            .contains("alpha budget line")
    );
}

/// rfrust L4: hits the socket must omit (secret names here) are filtered
/// before the limit, so a request still gets `limit` hits when more exist,
/// and `limited` says whether more may exist.
#[test]
fn omitted_hits_do_not_starve_the_limit() {
    let extra: Vec<(String, &str)> = (0..6)
        .map(|i| (format!("gamma/zebrafind{i}.env"), "K=1\n"))
        .chain([
            ("gamma/zebrafind notes one.txt".to_string(), "x\n"),
            ("gamma/zebrafind notes two.txt".to_string(), "x\n"),
        ])
        .collect();
    let extra: Vec<(&str, &str)> = extra.iter().map(|(n, b)| (n.as_str(), *b)).collect();
    let f = Fixture::with(&extra);
    f.start();
    let mut c = Client::connect(&f.sock());
    let all = c.call(json!({"version":1,"id":1,"method":"search","query":"zebrafind","limit":20}));
    assert_eq!(all["hits"].as_array().unwrap().len(), 8, "{all}");
    let names: Vec<String> = all["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["name"].as_str().unwrap().to_string())
        .collect();
    let first_txt = names.iter().position(|n| n.ends_with(".txt")).unwrap();
    assert!(first_txt >= 2, "secret names rank first here: {names:?}");
    let two = c.call(json!({"version":1,"id":2,"method":"search","query":"zebrafind","limit":2,"exclude_sensitive":true}));
    let hits: Vec<&str> = two["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["name"].as_str().unwrap())
        .collect();
    assert_eq!(hits.len(), 2, "{two}");
    assert!(hits.iter().all(|n| n.ends_with(".txt")));
    assert_eq!(two["limited"], false, "exactly two pass: {two}");
    assert!(two["omitted_sensitive"].as_u64().unwrap() >= 1);
    let one = c.call(json!({"version":1,"id":3,"method":"search","query":"zebrafind","limit":1,"exclude_sensitive":true}));
    assert_eq!(one["hits"].as_array().unwrap().len(), 1);
    assert_eq!(one["limited"], true, "a second passing hit exists: {one}");
    let few = c.call(json!({"version":1,"id":4,"method":"search","query":"zebrafind","limit":20,"exclude_sensitive":true}));
    assert_eq!(few["hits"].as_array().unwrap().len(), 2);
    assert_eq!(few["limited"], false);
}

#[test]
fn start_argument_is_a_plain_path_or_an_options_object() {
    use live_service::ServiceOptions;
    let (path, options) = ServiceOptions::parse_start_argument(b"/tmp/x.sock").unwrap();
    assert_eq!(path, PathBuf::from("/tmp/x.sock"));
    assert_eq!(options, ServiceOptions::default());
    assert!(
        !options.preview_text,
        "the original form keeps previews off"
    );
    let (path, options) =
        ServiceOptions::parse_start_argument(br#"{"socket":"/tmp/y.sock","future":1}"#).unwrap();
    assert_eq!(
        (path, options.preview_text),
        (PathBuf::from("/tmp/y.sock"), false)
    );
    for bad in [
        &br#"{"preview_text":true}"#[..],
        br#"{"socket":"/s","preview_text":"yes"}"#,
        b"{not json",
        b"{}",
        br#"{"socket":"/s","preview_text":true"#,
    ] {
        assert!(ServiceOptions::parse_start_argument(bad).is_err());
    }
}

#[test]
fn concurrent_clients_get_their_own_answers() {
    let f = Fixture::new();
    f.start();
    let sock = f.sock();
    let threads: Vec<_> = (0..8)
        .map(|t| {
            let sock = sock.clone();
            std::thread::spawn(move || {
                let mut c = Client::connect(&sock);
                for i in 1..=25u64 {
                    let q = if (t + i) % 2 == 0 {
                        "report-alpha"
                    } else {
                        "report-beta"
                    };
                    let reply = c.call(json!({"version":1,"id":i,"method":"search","query":q}));
                    assert_eq!(reply["id"], i);
                    let p = paths(&reply);
                    assert_eq!(p.len(), 1, "{reply}");
                    assert!(p[0].ends_with(&format!("{q}.txt")));
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
}

#[test]
fn cancel_mid_query_and_busy_connection() {
    let f = Fixture::new();
    f.start();
    let mut c = Client::connect(&f.sock());
    let mut other = Client::connect(&f.sock());
    // Hold the engine's search lock so the request is deterministically in flight.
    let guard = f.engine.shared.lock().unwrap();
    c.send(&json!({"version":1,"id":1,"method":"search","query":"report"}));
    std::thread::sleep(Duration::from_millis(100));
    let busy = c.call(json!({"version":1,"id":2,"method":"search","query":"report"}));
    assert_eq!(busy["error"], "busy");
    // The other client's cancel cannot touch this client's request.
    let foreign = other.call(json!({"version":1,"id":1,"method":"cancel","cancel_id":1}));
    assert_eq!(foreign["cancelled"], false);
    let cancel = c.call(json!({"version":1,"id":3,"method":"cancel","cancel_id":1}));
    assert_eq!(cancel["cancelled"], true);
    drop(guard);
    let result = c.recv().unwrap();
    assert_eq!(result["id"], 1);
    assert_eq!(result["error"], "cancelled");
    // The app's own (uncancellable) queries are unaffected by client cancels.
    assert_eq!(f.engine.query(b"report").items.len(), 2);
    let after = c.call(json!({"version":1,"id":4,"method":"search","query":"report"}));
    assert_eq!(paths(&after).len(), 2);
}

#[test]
fn kill_server_client_sees_error_then_restart_and_stale_socket() {
    let f = Fixture::new();
    f.start();
    let mut c = Client::connect(&f.sock());
    assert_eq!(
        c.call(json!({"version":1,"id":1,"method":"hello"}))["protocol"]["major"],
        1
    );
    live_service::stop(&f.engine);
    assert!(c.recv().is_none(), "client sees EOF when the server stops");
    assert!(!f.sock().exists(), "socket removed on clean stop");
    assert!(UnixStream::connect(f.sock()).is_err());
    // A crashed server leaves a stale socket file: bind, then drop without unlinking.
    drop(UnixListener::bind(f.sock()).unwrap());
    assert!(f.sock().exists());
    f.start();
    let mut c = Client::connect(&f.sock());
    assert_eq!(
        paths(&c.call(json!({"version":1,"id":1,"method":"search","query":"report"}))).len(),
        2
    );
    // A non-socket at the path is never deleted.
    live_service::stop(&f.engine);
    std::fs::write(f.sock(), b"user file").unwrap();
    assert!(live_service::start(&f.engine, &f.sock()).is_err());
    assert_eq!(std::fs::read(f.sock()).unwrap(), b"user file");
}

#[test]
fn second_server_without_writer_lock_cannot_steal_a_live_socket() {
    let f = Fixture::new();
    f.start();
    let g = Fixture::new();
    let err = live_service::start(&g.engine, &f.sock()).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);
    let mut c = Client::connect(&f.sock());
    assert_eq!(
        c.call(json!({"version":1,"id":1,"method":"hello"}))["protocol"]["major"],
        1
    );
}

#[test]
fn engine_destroy_stops_service_and_removes_socket() {
    let f = Fixture::new();
    f.start();
    let mut c = Client::connect(&f.sock());
    f.engine.destroy();
    assert!(c.recv().is_none());
    assert!(!f.sock().exists());
}

#[test]
fn client_limit_and_oversized_line() {
    let f = Fixture::new();
    f.start();
    let held: Vec<_> = (0..MAX_CLIENTS)
        .map(|_| Client::connect(&f.sock()))
        .collect();
    std::thread::sleep(Duration::from_millis(100));
    let mut extra = Client::connect(&f.sock());
    let refused = extra.recv().unwrap();
    assert_eq!(refused["error"], "busy");
    drop(held);
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut c = loop {
        let mut c = Client::connect(&f.sock());
        c.send(&json!({"version":1,"id":1,"method":"hello"}));
        let reply = c.recv().unwrap();
        if reply.get("error").is_none() {
            break c;
        }
        assert!(Instant::now() < deadline, "slots never freed");
        std::thread::sleep(Duration::from_millis(50));
    };
    let big = format!(
        "{{\"version\":1,\"id\":2,\"method\":\"search\",\"query\":\"{}\"}}\n",
        "x".repeat(70 * 1024)
    );
    let _ = c.writer.write_all(big.as_bytes());
    let reply = c.recv().unwrap();
    assert_eq!(reply["error"], "request_too_large");
    assert!(
        c.recv().is_none(),
        "connection closed after an oversized line"
    );
}

/// LS-2: an idle connection is told `idle_timeout` and closed, which frees
/// its slot; a connection that keeps asking stays open past the deadline.
#[test]
fn idle_connections_time_out_and_free_their_slots() {
    let f = Fixture::new();
    let limits = Limits {
        max_clients: 2,
        idle_timeout: Duration::from_millis(400),
        line_timeout: Duration::from_secs(5),
    };
    live_service::start_with_limits(&f.engine, &f.sock(), limits).unwrap();
    let mut idle = Client::connect(&f.sock());
    let mut chatty = Client::connect(&f.sock());
    std::thread::sleep(Duration::from_millis(50));
    let mut refused = Client::connect(&f.sock());
    assert_eq!(refused.recv().unwrap()["error"], "busy", "max_clients = 2");
    // The chatty client asks every 100 ms for longer than the idle timeout.
    let started = Instant::now();
    let mut id = 0;
    while started.elapsed() < Duration::from_millis(900) {
        id += 1;
        let hello = chatty.call(json!({"version":1,"id":id,"method":"hello"}));
        assert!(hello.get("error").is_none(), "{hello}");
        assert_eq!(hello["limits"]["clients_max"], 2);
        assert_eq!(hello["limits"]["idle_timeout_ms"], 400);
        std::thread::sleep(Duration::from_millis(100));
    }
    let closed = idle.recv().expect("idle_timeout notice");
    assert_eq!(closed["error"], "idle_timeout");
    assert!(idle.recv().is_none(), "idle connection closed");
    // The idle client's slot is free again.
    let mut next = Client::connect(&f.sock());
    let hello = next.call(json!({"version":1,"id":1,"method":"hello"}));
    assert!(hello.get("error").is_none(), "{hello}");
    id += 1;
    let still = chatty.call(json!({"version":1,"id":id,"method":"status"}));
    assert!(
        still.get("error").is_none(),
        "chatty client still served: {still}"
    );
}

/// LS-2: a request line that starts but never ends is cut off after the line
/// deadline even while bytes keep trickling in (so it is never idle).
#[test]
fn unfinished_request_line_times_out() {
    let f = Fixture::new();
    let limits = Limits {
        max_clients: 4,
        idle_timeout: Duration::from_secs(5),
        line_timeout: Duration::from_millis(400),
    };
    live_service::start_with_limits(&f.engine, &f.sock(), limits).unwrap();
    let mut c = Client::connect(&f.sock());
    let started = Instant::now();
    c.writer.write_all(b"{\"version\":1,").unwrap();
    while started.elapsed() < Duration::from_millis(1500) {
        if c.writer.write_all(b" ").is_err() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let reply = c.recv().expect("request_timeout notice");
    assert_eq!(reply["error"], "request_timeout");
    assert!(c.recv().is_none(), "connection closed");
    // Defaults are the documented ones.
    let d = Limits::default();
    assert_eq!(d.max_clients, MAX_CLIENTS);
    assert_eq!(d.idle_timeout, live_service::IDLE_TIMEOUT);
    assert_eq!(d.line_timeout, live_service::LINE_TIMEOUT);
    assert!(
        live_service::start_with_limits(
            &f.engine,
            &f.sock(),
            Limits {
                max_clients: 0,
                ..d
            }
        )
        .is_err()
    );
}

#[test]
fn live_changes_are_visible_without_a_snapshot() {
    let f = Fixture::new();
    f.start();
    let mut c = Client::connect(&f.sock());
    std::fs::write(f.tree.join("alpha/freshly-created-zq.txt"), b"x").unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut id = 0;
    loop {
        id += 1;
        let reply =
            c.call(json!({"version":1,"id":id,"method":"search","query":"freshly-created-zq"}));
        if paths(&reply).len() == 1 {
            assert!(reply["freshness"]["last_fsevent_ms"].as_u64().unwrap() > 0);
            break;
        }
        assert!(
            Instant::now() < deadline,
            "live change never appeared (watching={})",
            reply["freshness"]["watching"]
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}
