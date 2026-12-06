//! M2-090: the `findit` CLI prefers the live shared-index socket and falls back
//! to the saved snapshot with an explicit stale-snapshot notice. The server runs
//! `findit_engine::live_service::start_with_options` in-process, the same
//! `live_service` the app runs.
#![forbid(unsafe_code)]
use findit_engine::engine::{Engine, Options};
use findit_engine::live_service::{self, ServiceOptions};
use serde_json::Value;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;
use std::time::{Duration, Instant};

const FINDIT: &str = env!("CARGO_BIN_EXE_findit-cli");

struct Fixture {
    _temp: tempfile::TempDir,
    tree: PathBuf,
    support: PathBuf,
    runtime: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::Builder::new()
            .prefix("fc")
            .tempdir_in("/tmp")
            .unwrap();
        let base = temp.path().canonicalize().unwrap();
        let tree = base.join("t");
        let support = base.join("a");
        let runtime = base.join("r");
        std::fs::create_dir_all(&runtime).unwrap();
        std::fs::create_dir_all(tree.join("docs")).unwrap();
        std::fs::write(tree.join("docs/quarterly-zq.txt"), b"quarterly budget\n").unwrap();
        std::fs::write(tree.join("docs/other-zq.md"), b"other\n").unwrap();
        let out = Command::new(FINDIT)
            .args([
                "--index",
                "--root",
                tree.to_str().unwrap(),
                "--app-support",
                support.to_str().unwrap(),
                "-q",
                "quarterly",
            ])
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        Self {
            _temp: temp,
            tree,
            support,
            runtime,
        }
    }
    fn sock(&self) -> PathBuf {
        self.runtime.join("findit").join("live-index.sock")
    }
    fn findit(&self, args: &[&str]) -> Output {
        Command::new(FINDIT)
            .env("XDG_RUNTIME_DIR", &self.runtime)
            .args(["--app-support", self.support.to_str().unwrap()])
            .args(args)
            .output()
            .unwrap()
    }
    fn serve(&self) -> Server {
        let mut options = Options::new(vec![self.tree.as_os_str().as_bytes().to_vec()]);
        options.max_results = 100;
        options.index_tags = false;
        options.persist = true;
        options.app_support_dir = Some(self.support.as_os_str().as_bytes().to_vec());
        options.index_content = true;
        let engine = Engine::create(options).unwrap();
        engine.wait_idle();
        live_service::start_with_options(&engine, &self.sock(), ServiceOptions::default()).unwrap();
        Server {
            engine: Some(engine),
        }
    }
}

struct Server {
    engine: Option<Arc<Engine>>,
}

impl Server {
    /// Clean stop: destroys the engine and removes the socket.
    fn stop(mut self) {
        if let Some(engine) = self.engine.take() {
            engine.destroy();
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some(engine) = self.engine.take() {
            engine.destroy();
        }
    }
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}
fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}
fn object(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("stdout: {}", stdout(out)))
}

fn wait_for(path: &Path, query: &str, f: &Fixture) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let out = f.findit(&["--live", "-q", query]);
        if stdout(&out)
            .lines()
            .any(|l| l.ends_with(path.file_name().unwrap().to_str().unwrap()))
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "live index never showed {}: {}",
            path.display(),
            stderr(&out)
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn cli_prefers_live_socket_and_falls_back_with_stale_notice() {
    let f = Fixture::new();
    // No server: snapshot answers, with an explicit stale notice.
    let out = f.findit(&["quarterly-zq"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(stdout(&out).contains("quarterly-zq.txt"));
    let err = stderr(&out);
    assert!(err.contains("live index unavailable (no live index server); using stale snapshot from 20"), "{err}");
    let snap = object(&f.findit(&["--format", "json", "quarterly-zq"]));
    assert_eq!(snap["source"], "snapshot");
    assert!(
        snap["stale_notice"]
            .as_str()
            .unwrap()
            .contains("stale snapshot from")
    );
    assert!(snap["warning"].is_null());
    let required = f.findit(&["--live", "quarterly-zq"]);
    assert_eq!(required.status.code(), Some(3));
    assert!(stderr(&required).contains("--live"));
    // Explicit --snapshot: no notice.
    let explicit = f.findit(&["--snapshot", "quarterly-zq"]);
    assert_eq!(explicit.status.code(), Some(0));
    assert!(
        !stderr(&explicit).contains("notice"),
        "{}",
        stderr(&explicit)
    );
    let snapshot_json = f.findit(&["--snapshot", "--json", "-q", "quarterly-zq"]);

    let server = f.serve();
    let live = f.findit(&["quarterly-zq"]);
    assert_eq!(live.status.code(), Some(0), "{}", stderr(&live));
    assert!(stdout(&live).contains("quarterly-zq.txt"));
    assert!(stderr(&live).contains("source=live"), "{}", stderr(&live));
    assert!(!stderr(&live).contains("stale"));
    let lj = object(&f.findit(&["--format", "json", "quarterly-zq"]));
    assert_eq!(lj["source"], "live");
    assert_eq!(lj["items"][0]["title"], "quarterly-zq.txt");
    assert_eq!(lj["items"][0]["kind"], "file");
    assert!(lj["freshness"]["generation"].is_u64());
    // --json hit lines keep the snapshot's keys (same consumer contract).
    let live_json = f.findit(&["--json", "-q", "quarterly-zq"]);
    let keys = |out: &Output| -> Vec<String> {
        let v: Value = serde_json::from_str(stdout(out).lines().next().unwrap()).unwrap();
        v.as_object().unwrap().keys().cloned().collect()
    };
    assert_eq!(keys(&live_json), keys(&snapshot_json));
    // Status and snippets go through the live service too.
    let status = object(&f.findit(&["status"]));
    assert_eq!(status["source"], "live");
    assert_eq!(status["state"], "ready");
    // rfrust L4: the snapshot status keys are present live too.
    assert!(status["content_index"].is_string(), "{status}");
    assert!(status["offline"].is_array(), "{status}");
    assert_eq!(status["unreadable_dirs"], 0, "{status}");
    assert!(status["unreadable_sample"].is_array(), "{status}");
    // A ready index gets no scanning notice.
    assert!(
        !stderr(&live).contains("still scanning"),
        "{}",
        stderr(&live)
    );
    let doc = f.tree.join("docs/quarterly-zq.txt");
    let snippets = f.findit(&["snippets", doc.to_str().unwrap(), "content:budget"]);
    assert_eq!(snippets.status.code(), Some(0), "{}", stderr(&snippets));
    let rows: Value = serde_json::from_slice(&snippets.stdout).unwrap();
    assert!(
        rows.as_array().unwrap()[0]["text"]
            .as_str()
            .unwrap()
            .contains("budget")
    );
    // --scope restricts through the live request's roots.
    let scoped = f.findit(&["--scope", "/usr", "-q", "quarterly-zq"]);
    assert_eq!(scoped.status.code(), Some(1));
    // An unsaved live change is visible to the CLI immediately.
    let fresh = f.tree.join("docs/brand-new-zq.txt");
    std::fs::write(&fresh, b"x").unwrap();
    wait_for(&fresh, "brand-new-zq", &f);

    // Crash: a stale socket left behind is detected and the CLI falls back.
    server.stop();
    drop(std::os::unix::net::UnixListener::bind(f.sock()).unwrap());
    assert!(f.sock().exists(), "stale socket file remains");
    let after = f.findit(&["-q", "quarterly-zq"]);
    assert_eq!(after.status.code(), Some(0));
    assert!(
        stderr(&after).contains("stale socket; the live index is not running"),
        "{}",
        stderr(&after)
    );
    assert_eq!(f.findit(&["--live", "quarterly-zq"]).status.code(), Some(3));

    // Relaunch replaces the stale socket; clients reconnect.
    let server = f.serve();
    let back = f.findit(&["--live", "-q", "quarterly-zq"]);
    assert_eq!(back.status.code(), Some(0), "{}", stderr(&back));
    server.stop();
    assert!(!f.sock().exists(), "clean stop removes the socket");
}
