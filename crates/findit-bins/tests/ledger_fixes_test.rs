//! Regression-ledger and lifecycle fixes exercised through the shipped CLIs:
//! L-01 (read-only sidecars), L-11 (`dm:` across DST), and the engine bugs
//! found by the M2-104/M2-108 harnesses.
#![forbid(unsafe_code)]
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, SystemTime};
#[cfg(target_os = "macos")]
use std::time::UNIX_EPOCH;

const FINDIT: &str = env!("CARGO_BIN_EXE_findit-cli");

struct Tree {
    _temp: tempfile::TempDir,
    root: PathBuf,
    support: PathBuf,
}

impl Tree {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let root = base.join("root");
        let support = base.join("support");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&support).unwrap();
        Self {
            _temp: temp,
            root,
            support,
        }
    }
    fn file(&self, rel: &str, body: &str) -> PathBuf {
        let p = self.root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, body).unwrap();
        p
    }
    fn findit(&self, env: &[(&str, &str)], args: &[&str]) -> Output {
        let mut c = Command::new(FINDIT);
        c.arg("--app-support").arg(&self.support).args(args);
        c.env_remove("XDG_RUNTIME_DIR");
        for (k, v) in env {
            c.env(k, v);
        }
        c.output().unwrap()
    }
    fn index(&self, env: &[(&str, &str)], extra: &[&str]) -> Output {
        let root = self.root.to_str().unwrap().to_owned();
        let mut args = vec!["--index"];
        args.extend_from_slice(extra);
        args.extend_from_slice(&["--root", &root, "-q", "--", "zzzunusedseed"]);
        let out = self.findit(env, &args);
        // A miss on the seed query exits 1; anything else is an index failure.
        assert!(
            matches!(out.status.code(), Some(0 | 1)),
            "index failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }
    fn hits(&self, env: &[(&str, &str)], query: &str) -> Vec<String> {
        let out = self.findit(env, &["-q", "-n", "1000", query]);
        let mut v: Vec<String> = String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        v.sort();
        v
    }
}

#[cfg(target_os = "macos")]
fn set_mtime(path: &Path, epoch_s: i64) {
    let t = UNIX_EPOCH + Duration::from_secs(epoch_s as u64);
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(t)
        .unwrap();
}

/// Every file under `dir` with its bytes (a strict fingerprint).
fn fingerprint(dir: &Path) -> BTreeMap<PathBuf, (Vec<u8>, SystemTime)> {
    let mut out = BTreeMap::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).unwrap() {
            let e = e.unwrap();
            let m = e.metadata().unwrap();
            if m.is_dir() {
                stack.push(e.path());
            } else {
                out.insert(
                    e.path().strip_prefix(dir).unwrap().to_path_buf(),
                    (fs::read(e.path()).unwrap(), m.modified().unwrap()),
                );
            }
        }
    }
    out
}

fn chmod_tree(dir: &Path, dir_mode: u32) {
    fs::set_permissions(dir, fs::Permissions::from_mode(dir_mode)).unwrap();
    for e in fs::read_dir(dir).unwrap() {
        let e = e.unwrap();
        if e.metadata().unwrap().is_dir() {
            chmod_tree(&e.path(), dir_mode);
        }
    }
}

// ------------------------------------------------------------------ L-01

#[test]
fn l01_read_only_queries_create_no_sqlite_sidecars_even_in_a_read_only_index_dir() {
    let t = Tree::new();
    t.file("docs/alpha.txt", "alpha needle body\n");
    t.file("notes/beta.md", "beta second line\n");
    t.index(&[], &["--content"]);
    let before = fingerprint(&t.support);
    assert!(before.keys().any(|k| k.ends_with("content.sqlite")));
    let alpha = t.root.join("docs/alpha.txt");
    let reads: Vec<Vec<&str>> = vec![
        vec!["-q", "alpha"],
        vec!["--json", "-q", "beta"],
        vec!["status"],
        vec!["-q", "content:needle"],
        vec!["snippets", alpha.to_str().unwrap(), "needle"],
    ];
    for args in &reads {
        let out = t.findit(&[], args);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    assert_eq!(
        fingerprint(&t.support),
        before,
        "writable index dir changed"
    );
    // The same reads against a read-only index directory still answer.
    chmod_tree(&t.support, 0o555);
    let outs: Vec<Output> = reads.iter().map(|a| t.findit(&[], a)).collect();
    let content = t.hits(&[], "content:needle");
    let after = fingerprint(&t.support);
    chmod_tree(&t.support, 0o755);
    for (args, out) in reads.iter().zip(&outs) {
        assert!(
            out.status.success(),
            "{args:?} on read-only dir: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    assert_eq!(content, [alpha.to_str().unwrap()]);
    assert_eq!(after, before, "read-only index dir changed");
}

// ------------------------------------------------------------------ L-11

/// Independent oracle: BSD `date` converts local wall time to epoch.
#[cfg(target_os = "macos")]
fn local_epoch(zone: &str, wall: &str) -> i64 {
    let out = Command::new("/bin/date")
        .env("TZ", zone)
        .args(["-j", "-f", "%Y-%m-%d %H:%M:%S", wall, "+%s"])
        .output()
        .unwrap();
    String::from_utf8(out.stdout)
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

#[cfg(target_os = "macos")]
fn shift_day(date: &str, delta: i64) -> String {
    let out = Command::new("/bin/date")
        .env("TZ", "UTC")
        .args([
            "-j",
            "-v",
            &format!("{delta:+}d"),
            "-f",
            "%Y-%m-%d",
            date,
            "+%Y-%m-%d",
        ])
        .output()
        .unwrap();
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

#[cfg(target_os = "macos")]
#[test]
fn l11_dm_dates_use_each_dates_own_utc_offset_across_dst_in_several_zones() {
    // Both seasons in every zone (one is always opposite today's), plus the
    // 23/25-hour transition days and a zone whose midnight is skipped.
    let cases: &[(&str, &[&str])] = &[
        (
            "America/Los_Angeles",
            &["2026-01-15", "2026-07-15", "2026-03-08", "2026-11-01"],
        ),
        (
            "Australia/Sydney",
            &["2026-01-15", "2026-07-15", "2026-04-05", "2026-10-04"],
        ),
        (
            "Europe/Berlin",
            &["2026-01-15", "2026-07-15", "2026-03-29", "2026-10-25"],
        ),
        (
            "America/Santiago",
            &["2026-01-15", "2026-07-15", "2026-09-06", "2026-04-05"],
        ),
    ];
    let mut failures = Vec::new();
    for (zone, dates) in cases {
        let t = Tree::new();
        let env = [("TZ", *zone)];
        for (i, date) in dates.iter().enumerate() {
            let (prev, next) = (shift_day(date, -1), shift_day(date, 1));
            for (tag, wall) in [
                ("early", format!("{date} 00:30:00")),
                ("late", format!("{date} 23:30:00")),
                ("prev", format!("{prev} 23:30:00")),
                ("next", format!("{next} 00:30:00")),
            ] {
                let p = t.file(&format!("dst{i}{tag}.txt"), "");
                set_mtime(&p, local_epoch(zone, &wall));
            }
        }
        t.index(&env, &[]);
        for (i, date) in dates.iter().enumerate() {
            let got: Vec<String> = t
                .hits(&env, &format!("dst{i} dm:{date}"))
                .iter()
                .map(|p| {
                    Path::new(p)
                        .file_stem()
                        .unwrap()
                        .to_string_lossy()
                        .into_owned()
                })
                .collect();
            let want = [format!("dst{i}early"), format!("dst{i}late")];
            if got != want {
                failures.push(format!("{zone} {date}: {got:?}"));
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

// ------------------------------------------------------------------ L-08

/// Startup log lines of one `findit --index -v` run.
fn startup_log(root: &Path, support: Option<&Path>) -> Vec<String> {
    let temp = support.is_none().then(|| tempfile::tempdir().unwrap());
    let dir = support.unwrap_or_else(|| temp.as_ref().unwrap().path());
    let out = Command::new(FINDIT)
        .arg("--index")
        .arg("--root")
        .arg(root)
        .arg("--app-support")
        .arg(dir)
        .args(["-v", "-q", "--", "zzzunusedseed"])
        .output()
        .unwrap();
    assert!(
        matches!(out.status.code(), Some(0 | 1)),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stderr)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn position(lines: &[String], prefix: &str) -> Option<usize> {
    lines.iter().position(|l| l.contains(prefix))
}

#[test]
fn l08_watcher_line_precedes_walk_done_and_walk_done_precedes_compact() {
    let small = Tree::new();
    small.file("docs/one.txt", "");
    let large = Tree::new();
    for i in 0..4000 {
        large.file(&format!("d{}/f{i}.txt", i % 40), "");
    }
    for (label, tree, runs) in [("small", &small, 15), ("4k", &large, 5)] {
        for run in 0..runs {
            let lines = startup_log(&tree.root, None);
            let watch = position(&lines, "fsevents: watching");
            let walk = position(&lines, "walk done:");
            let compact = position(&lines, "compact:");
            assert!(
                matches!((watch, walk), (Some(a), Some(b)) if a < b),
                "{label} run {run}: {lines:#?}"
            );
            if let Some(c) = compact {
                assert!(walk.unwrap() < c, "{label} run {run}: {lines:#?}");
            }
        }
    }
    // Persisted restart over a replayable snapshot: watcher line, no walk line.
    let support = small.support.join("persist");
    fs::create_dir_all(&support).unwrap();
    let first = startup_log(&small.root, Some(&support));
    assert!(position(&first, "fsevents: watching") < position(&first, "walk done:"));
    let again = startup_log(&small.root, Some(&support));
    assert!(
        position(&again, "fsevents: watching").is_some(),
        "{again:#?}"
    );
    assert_eq!(position(&again, "walk done:"), None, "{again:#?}");
}

// ------------------------------------------- M2-104 bug 2: damaged content

fn damage(path: &Path, how: &str) {
    let data = fs::read(path).unwrap();
    let out = match how {
        "zero-length" => Vec::new(),
        "truncate-half" => data[..data.len() / 2].to_vec(),
        "header-garbage" => {
            let mut b = data.clone();
            b[..64].copy_from_slice(&[0xde; 64]);
            b
        }
        "tail-bitflip" => {
            let mut b = data.clone();
            let n = b.len();
            for i in (n - 4096..n).step_by(97) {
                b[i] ^= 0xff;
            }
            b
        }
        _ => unreachable!(),
    };
    fs::write(path, out).unwrap();
}

#[test]
fn damaged_content_db_warns_readers_and_the_writer_rebuilds_it() {
    for how in [
        "zero-length",
        "truncate-half",
        "header-garbage",
        "tail-bitflip",
    ] {
        let t = Tree::new();
        for i in 0..300 {
            t.file(
                &format!("notes/n{i}.txt"),
                &format!("body {i} quokkaneedle filler\n"),
            );
        }
        t.index(&[], &["--content"]);
        let db = t.support.join("index/content.sqlite");
        let healthy = t.hits(&[], "content:quokkaneedle");
        let names = t.hits(&[], "n7");
        assert!(!healthy.is_empty() && !names.is_empty());
        damage(&db, how);
        // Reader: names still answer; content: is reported, never silent.
        assert_eq!(t.hits(&[], "n7"), names, "{how}: name query");
        let out = t.findit(&[], &["-q", "-n", "1000", "content:quokkaneedle"]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        let mut got: Vec<String> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::to_owned)
            .collect();
        got.sort();
        // Either the damage is not on the pages this query reads and the
        // answer is unchanged, or it is reported: never a silent short answer.
        if got != healthy {
            assert_eq!(out.status.code(), Some(1), "{how}");
            assert!(
                got.is_empty(),
                "{how}: no content hits from a damaged store"
            );
            assert!(
                stderr.contains("content index is damaged"),
                "{how}: {stderr}"
            );
        } else {
            assert_eq!(how, "tail-bitflip", "header damage is always found at open");
        }
        if how != "tail-bitflip" {
            // Found at open; deeper damage is only found when a query reads it.
            let status = String::from_utf8(t.findit(&[], &["status"]).stdout).unwrap();
            assert!(
                status.contains("\"content_index\":\"damaged\""),
                "{how}: {status}"
            );
        }
        // Writer: discards, rebuilds and answers again.
        let rebuilt = t.index(&[], &["--content", "-v"]);
        let log = String::from_utf8_lossy(&rebuilt.stderr);
        assert!(
            log.contains("discarding it and re-indexing bodies"),
            "{how}: {log}"
        );
        assert_eq!(
            t.hits(&[], "content:quokkaneedle"),
            healthy,
            "{how}: after rebuild"
        );
        let status = String::from_utf8(t.findit(&[], &["status"]).stdout).unwrap();
        assert!(
            status.contains("\"content_index\":\"ok\""),
            "{how}: {status}"
        );
    }
}

// ------------------------------------ M2-104 bug 3: offline volumes / roots

fn stderr_of(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn missing_root_is_reported_offline_and_its_hits_are_hidden_unless_asked() {
    let t = Tree::new();
    let ext = t.root.parent().unwrap().join("ext");
    fs::create_dir_all(&ext).unwrap();
    fs::write(ext.join("okapi2.txt"), "b").unwrap();
    t.file("okapi1.txt", "a");
    let root = t.root.to_str().unwrap().to_owned();
    let out = t.findit(
        &[],
        &[
            "--index",
            "--root",
            &root,
            "--root",
            ext.to_str().unwrap(),
            "-q",
            "--",
            "zz",
        ],
    );
    assert!(
        matches!(out.status.code(), Some(0 | 1)),
        "{}",
        stderr_of(&out)
    );
    assert_eq!(t.hits(&[], "okapi").len(), 2);
    let online = t.findit(&[], &["-q", "okapi"]);
    assert!(!stderr_of(&online).contains("is offline"));
    fs::rename(&ext, ext.with_extension("gone")).unwrap(); // simulated unmount
    let out = t.findit(&[], &["-q", "okapi"]);
    let paths = String::from_utf8(out.stdout.clone()).unwrap();
    assert_eq!(paths.lines().count(), 1, "{paths}");
    assert!(paths.contains("okapi1.txt"));
    assert!(
        stderr_of(&out).contains(") is offline (not mounted); its 1 indexed entries are hidden")
    );
    let asked = t.findit(&[], &["-q", "--json", "okapi is:offline"]);
    let json = String::from_utf8(asked.stdout).unwrap();
    assert_eq!(json.lines().count(), 1, "{json}");
    assert!(
        json.contains("okapi2.txt") && json.contains("\"file_flags\":16"),
        "{json}"
    );
    let status = String::from_utf8(t.findit(&[], &["status"]).stdout).unwrap();
    assert!(
        status.contains("\"offline\":[{\"name\":\"ext\""),
        "{status}"
    );
}

/// Runs `cmd` with a deadline; `None` when it fails or times out.
fn run_with_timeout(cmd: &mut Command, secs: u64) -> Option<Output> {
    let mut child = cmd
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .ok()?;
    let deadline = std::time::Instant::now() + Duration::from_secs(secs);
    loop {
        if child.try_wait().ok()?.is_some() {
            let out = child.wait_with_output().ok()?;
            return out.status.success().then_some(out);
        }
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
#[ignore = "slow hdiutil disk-image mount unavailable in sandbox"]
fn detached_disk_image_is_offline_for_the_read_only_cli() {
    let t = Tree::new();
    let base = t.root.parent().unwrap().to_path_buf();
    let (dmg, mnt) = (base.join("vol.dmg"), base.join("mnt"));
    fs::create_dir_all(&mnt).unwrap();
    t.file("okapi1.txt", "a");
    let created = run_with_timeout(
        Command::new("/usr/bin/hdiutil")
            .args(["create", "-size", "4m", "-fs", "HFS+", "-volname"])
            .arg("FixEngVol")
            .arg("-o")
            .arg(&dmg)
            .arg("-quiet"),
        60,
    );
    let attached = created.and_then(|_| {
        run_with_timeout(
            Command::new("/usr/bin/hdiutil")
                .arg("attach")
                .arg(&dmg)
                .arg("-mountpoint")
                .arg(&mnt)
                .args(["-nobrowse", "-quiet"]),
            60,
        )
    });
    assert!(
        attached.is_some(),
        "hdiutil could not create/attach a disk image here; use the missing-root test"
    );
    // Never leave the image attached if an assertion fails.
    struct Attached(PathBuf);
    impl Drop for Attached {
        fn drop(&mut self) {
            if self.0.join("okapi2.txt").exists() {
                let _ = run_with_timeout(
                    Command::new("/usr/bin/hdiutil")
                        .arg("detach")
                        .arg(&self.0)
                        .args(["-force", "-quiet"]),
                    60,
                );
            }
        }
    }
    let _attached = Attached(mnt.clone());
    fs::write(mnt.join("okapi2.txt"), "b").unwrap();
    let root = t.root.to_str().unwrap().to_owned();
    let out = t.findit(
        &[],
        &[
            "--index",
            "--root",
            &root,
            "--root",
            mnt.to_str().unwrap(),
            "-q",
            "--",
            "zz",
        ],
    );
    let detached = run_with_timeout(
        Command::new("/usr/bin/hdiutil")
            .arg("detach")
            .arg(&mnt)
            .arg("-quiet"),
        60,
    )
    .or_else(|| {
        run_with_timeout(
            Command::new("/usr/bin/hdiutil")
                .arg("detach")
                .arg(&mnt)
                .args(["-force", "-quiet"]),
            60,
        )
    });
    assert!(
        matches!(out.status.code(), Some(0 | 1)),
        "{}",
        stderr_of(&out)
    );
    assert!(detached.is_some(), "hdiutil detach failed");
    let volumes = fs::read_to_string(t.support.join("index/volumes.json")).unwrap();
    assert!(
        volumes.contains("\"mounted\":true"),
        "registered as a volume: {volumes}"
    );
    let out = t.findit(&[], &["-q", "okapi"]);
    let paths = String::from_utf8(out.stdout.clone()).unwrap();
    assert_eq!(paths.lines().count(), 1, "{paths}");
    assert!(
        stderr_of(&out).contains("is offline (not mounted)"),
        "{}",
        stderr_of(&out)
    );
    let asked = t.findit(&[], &["-q", "--json", "okapi is:offline"]);
    let json = String::from_utf8(asked.stdout).unwrap();
    assert!(
        json.contains("okapi2.txt") && json.contains("\"file_flags\":16"),
        "{json}"
    );
}

// ------------------------------------- M2-104 bug 4: unreadable folders

#[test]
fn unreadable_folders_are_reported_by_index_and_status() {
    let t = Tree::new();
    t.file("locked/inner/secretfile.txt", "x");
    t.file("open/visible.txt", "y");
    let locked = t.root.join("locked");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    let out = t.index(&[], &[]);
    let status = String::from_utf8(t.findit(&[], &["status"]).stdout).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("findit: notice: 1 folder(s) could not be read (permission denied)")
            && err.contains(locked.to_str().unwrap()),
        "{err}"
    );
    let sample = format!(
        "\"unreadable_dirs\":1,\"unreadable_sample\":[\"{}\"]",
        locked.display()
    );
    assert!(status.contains(&sample), "{status}");
}

// ------------------------------------- M2-108: paths over PATH_MAX (1024)

/// `levels` nested `deeplevel` folders under `dir` with a leaf file, built
/// with relative `cd` so no single path argument exceeds PATH_MAX.
fn deep_tree(dir: &Path, levels: usize, leaf: &str) {
    let script = format!(
        "cd \"$1\" && i=0; while [ $i -lt {levels} ]; do mkdir deeplevel && cd deeplevel || exit 1; i=$((i+1)); done; : > {leaf}"
    );
    let ok = Command::new("/bin/sh")
        .args(["-c", &script, "sh"])
        .arg(dir)
        .status()
        .unwrap();
    assert!(ok.success());
}

#[test]
fn paths_over_path_max_are_full_hits_and_depth_limits_are_reported() {
    let t = Tree::new();
    deep_tree(&t.root, 110, "deep-leaf-marker.txt");
    let deep = t.root.join("over");
    fs::create_dir(&deep).unwrap();
    deep_tree(&deep, 140, "too-deep-marker.txt");
    let out = t.index(&[], &[]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("folder(s) are deeper than 128 levels"),
        "{err}"
    );
    let expected = {
        let mut p = t.root.to_str().unwrap().to_owned();
        for _ in 0..110 {
            p.push_str("/deeplevel");
        }
        p + "/deep-leaf-marker.txt"
    };
    assert!(
        expected.len() > 1100,
        "fixture must exceed PATH_MAX: {}",
        expected.len()
    );
    for args in [
        vec!["-q", "deep-leaf-marker"],
        vec!["-q", "--json", "deep-leaf-marker"],
    ] {
        let got = String::from_utf8(t.findit(&[], &args).stdout).unwrap();
        assert_eq!(got.lines().count(), 1, "{args:?}");
        assert!(
            got.contains(&expected),
            "{args:?}: full path, not empty: {got:.200}"
        );
        assert!(!got.contains("\"path\":\"\""), "{args:?}");
    }
    // Every deeplevel folder is a hit with a non-empty path.
    let all = String::from_utf8(
        t.findit(&[], &["-q", "--json", "-n", "1000", "deeplevel"])
            .stdout,
    )
    .unwrap();
    assert!(all.lines().count() >= 200, "{}", all.lines().count());
    assert!(!all.contains("\"path\":\"\""));
    assert_eq!(
        t.hits(&[], "too-deep-marker").len(),
        0,
        "beyond the reported depth limit"
    );
}

/// M2-104: a content store an interrupted run left partial is reported by
/// `findit status` and by every `content:` query (stderr notice; the script
/// `warning`), never answered silently; name queries carry no notice; the next
/// `--index --content` run completes it and the notice goes away.
#[test]
fn partial_content_store_is_reported_until_the_next_run_completes_it() {
    use findit_store::content::{Coverage, Store};
    let t = Tree::new();
    for i in 0..50 {
        t.file(
            &format!("notes/n{i}.txt"),
            &format!("body {i} wombatneedle\n"),
        );
    }
    t.index(&[], &["--content"]);
    let status = |t: &Tree| String::from_utf8(t.findit(&[], &["status"]).stdout).unwrap();
    assert!(
        status(&t).contains("\"content_index\":\"ok\""),
        "{}",
        status(&t)
    );
    let complete = t.hits(&[], "content:wombatneedle");
    assert_eq!(complete.len(), 50);
    // What a killed run leaves behind: part of the bodies, coverage partial.
    {
        let store = Store::open(Some(&t.support), true, 0).unwrap();
        let paths: Vec<Vec<u8>> = store
            .meta_paths_after(0)
            .unwrap()
            .into_iter()
            .map(|(_, p)| p)
            .collect();
        let forget: Vec<&[u8]> = paths.iter().take(20).map(Vec::as_slice).collect();
        store.commit_batch(&forget, &[], None, |_| {}).unwrap();
        store.set_coverage(Coverage::Partial).unwrap();
    }
    assert!(
        status(&t).contains("\"content_index\":\"partial\""),
        "{}",
        status(&t)
    );
    let out = t.findit(&[], &["-q", "-n", "1000", "content:wombatneedle"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("content index is incomplete"), "{stderr}");
    assert_eq!(String::from_utf8_lossy(&out.stdout).lines().count(), 30);
    let names = t.findit(&[], &["-q", "-n", "1000", "n7"]);
    assert!(!String::from_utf8_lossy(&names.stderr).contains("incomplete"));
    let script = t.findit(&[], &["--format", "alfred", "content:wombatneedle"]);
    let json = String::from_utf8_lossy(&script.stdout);
    assert!(json.contains("content index is incomplete"), "{json}");
    // The next run resumes and completes.
    let log = t.index(&[], &["--content", "-v"]);
    let log = String::from_utf8_lossy(&log.stderr);
    assert!(log.contains("scan queued 20 bodies"), "{log}");
    assert!(status(&t).contains("\"content_index\":\"ok\""));
    let out = t.findit(&[], &["-q", "-n", "1000", "content:wombatneedle"]);
    assert!(!String::from_utf8_lossy(&out.stderr).contains("incomplete"));
    let mut again: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_owned)
        .collect();
    again.sort();
    assert_eq!(again, complete);
}
