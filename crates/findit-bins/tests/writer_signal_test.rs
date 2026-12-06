//! M2-104: a signalled `findit --index` never leaves a snapshot temporary, and
//! a SIGKILLed writer's temporary is removed by the next writer.
#![forbid(unsafe_code)]
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const FINDIT: &str = env!("CARGO_BIN_EXE_findit-cli");

fn tree(files: usize) -> (tempfile::TempDir, PathBuf, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let root = base.join("root");
    for i in 0..files {
        let dir = root.join(format!("d{:03}", i / 200));
        if i % 200 == 0 {
            fs::create_dir_all(&dir).unwrap();
        }
        fs::write(dir.join(format!("signal-file-{i:05}.md")), b"").unwrap();
    }
    let support = base.join("support");
    fs::create_dir_all(&support).unwrap();
    (temp, root, support)
}

fn index_cmd(root: &Path, support: &Path) -> Command {
    let mut c = Command::new(FINDIT);
    c.arg("--index")
        .arg("--root")
        .arg(root)
        .arg("--app-support")
        .arg(support)
        .args(["-q", "--", "zzzunusedseed"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    c
}

fn temporaries(support: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![support.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for e in fs::read_dir(&dir).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if e.file_name().to_string_lossy().contains(".tmp") {
                out.push(p.display().to_string());
            }
        }
    }
    out
}

fn hits(support: &Path, query: &str) -> usize {
    let out = Command::new(FINDIT)
        .arg("--app-support")
        .arg(support)
        .args(["-q", "-n", "1000", "--", query])
        .env_remove("XDG_RUNTIME_DIR")
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).lines().count()
}

#[test]
fn sigint_and_sigterm_never_leave_snapshot_temporaries() {
    let (_temp, root, support) = tree(6000);
    let t0 = Instant::now();
    assert!(matches!(
        index_cmd(&root, &support).status().unwrap().code(),
        Some(0 | 1)
    ));
    let full = t0.elapsed();
    let complete = hits(&support, "signal-file");
    assert!(complete > 0);
    let mut stopped = 0;
    for (n, frac) in [0.1, 0.3, 0.5, 0.7, 0.8, 0.9, 0.95, 0.97, 0.99, 1.0]
        .into_iter()
        .enumerate()
    {
        let signal = if n % 2 == 0 { "-INT" } else { "-TERM" };
        fs::write(root.join(format!("late-{n}.md")), b"").unwrap();
        let child = index_cmd(&root, &support).spawn().unwrap();
        std::thread::sleep(full.mul_f64(frac));
        let _ = Command::new("kill")
            .args([signal, &child.id().to_string()])
            .status();
        let out = child.wait_with_output().unwrap();
        let code = out.status.code();
        // 0/1: finished before the signal; 130/143: stopped cleanly.
        assert!(
            matches!(code, Some(0 | 1 | 130 | 143)),
            "{signal}@{frac}: {:?} {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        stopped += usize::from(matches!(code, Some(130 | 143)));
        assert_eq!(
            Vec::<String>::new(),
            temporaries(&support),
            "{signal}@{frac}"
        );
        // The saved index is whole: the previous or the new complete answers.
        let now = hits(&support, "signal-file");
        assert_eq!(complete, now, "{signal}@{frac}");
    }
    assert!(stopped > 0, "no run was stopped by its signal");
}

#[test]
fn next_writer_removes_a_dead_writers_temporary_and_keeps_a_live_ones() {
    let (_temp, root, support) = tree(50);
    assert!(matches!(
        index_cmd(&root, &support).status().unwrap().code(),
        Some(0 | 1)
    ));
    // A pid that has exited, and this (live) test process.
    let mut gone = Command::new("/usr/bin/true").spawn().unwrap();
    let dead = gone.id();
    gone.wait().unwrap();
    let index = support.join("index");
    let dead_tmp = index.join(format!("snapshot.fndt.{dead}.0123456789abcdef.tmp"));
    let live_tmp = index.join(format!(
        "snapshot.fndt.{}.0123456789abcdef.tmp",
        std::process::id()
    ));
    let legacy_tmp = index.join("snapshot.fndt.tmp");
    for p in [&dead_tmp, &live_tmp, &legacy_tmp] {
        fs::write(p, b"partial").unwrap();
    }
    // Read-only queries never delete anything.
    assert!(hits(&support, "signal-file") > 0);
    assert!(dead_tmp.exists() && legacy_tmp.exists());
    let started = Instant::now();
    assert!(matches!(
        index_cmd(&root, &support).status().unwrap().code(),
        Some(0 | 1)
    ));
    assert!(started.elapsed() < Duration::from_secs(60));
    assert!(
        !dead_tmp.exists(),
        "dead writer's temporary must be removed"
    );
    assert!(!legacy_tmp.exists(), "legacy temporary must be removed");
    assert!(live_tmp.exists(), "a live process's temporary must be kept");
}
