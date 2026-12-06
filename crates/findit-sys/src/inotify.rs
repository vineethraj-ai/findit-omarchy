//! Linux recursive inotify adapter. Notifications are coalesced into the same
//! `Raw` batches `prepare_batch` filters; the engine walker reconciles
//! directories. No replay cursor is fabricated: startup always reconciles
//! roots, and an inotify overflow marks the watcher unhealthy.
pub use crate::fsevents_common::*;
use findit_core::delta::FsEventOp;
use notify::event::ModifyKind;
use notify::{Config, EventKind, RecommendedWatcher, RecursiveMode, Watcher as NotifyWatcher};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const DEFAULT_COALESCE: Duration = Duration::from_millis(50);
const CHANNEL_CAP: usize = 8192;

struct State {
    stop: AtomicBool,
    healthy: AtomicBool,
    watching: AtomicBool,
    overflow: AtomicBool,
    need_root_rescan: AtomicBool,
    last: AtomicU64,
    flush: AtomicU64,
    flushed: AtomicU64,
    stats: Mutex<Stats>,
}
impl Default for State {
    fn default() -> Self {
        Self {
            stop: AtomicBool::new(false),
            healthy: AtomicBool::new(false),
            watching: AtomicBool::new(false),
            overflow: AtomicBool::new(false),
            need_root_rescan: AtomicBool::new(false),
            last: AtomicU64::new(0),
            flush: AtomicU64::new(0),
            flushed: AtomicU64::new(0),
            stats: Mutex::new(Stats::default()),
        }
    }
}
struct Running {
    watcher: RecommendedWatcher,
    thread: JoinHandle<()>,
}
enum Msg {
    Event(notify::Result<notify::Event>),
    Flush,
}
pub struct FsWatcher {
    state: Arc<State>,
    running: Mutex<Option<Running>>,
    apply: Arc<Mutex<Apply>>,
    prepare: Option<PrepareBatch>,
    persist: Option<PathBuf>,
    latency: Option<f64>,
    wake: Mutex<Option<mpsc::SyncSender<Msg>>>,
}
impl FsWatcher {
    pub fn new(persist: Option<PathBuf>, apply: Apply) -> Self {
        Self {
            state: Arc::default(),
            running: Mutex::new(None),
            apply: Arc::new(Mutex::new(apply)),
            prepare: None,
            persist,
            latency: None,
            wake: Mutex::new(None),
        }
    }
    pub fn with_cursor_sink(self, _sink: CursorSink) -> Self {
        self
    }
    pub fn with_batch_policy(mut self, prepare: PrepareBatch) -> Self {
        self.prepare = Some(prepare);
        self
    }
    pub fn with_latency(mut self, latency: Option<f64>) -> Self {
        self.latency = latency;
        self
    }
    pub fn start(&self, roots: &[Vec<u8>]) -> Result<(usize, u64), String> {
        let mut running = lock_mutex(&self.running);
        if running.is_some() {
            return Err("watcher already started".into());
        }
        if roots.is_empty() || roots.len() > MAX_ROOTS {
            return Err("invalid watcher root count".into());
        }
        let roots = parse_roots(roots)?;
        let interval = coalesce_interval(self.latency);
        let latency_ms = interval.as_millis() as u64;
        self.state.stop.store(false, Ordering::Release);
        let (tx, rx) = mpsc::sync_channel(CHANNEL_CAP);
        let callback_tx = tx.clone();
        let callback_state = self.state.clone();
        let mut watcher = match RecommendedWatcher::new(
            move |event: notify::Result<notify::Event>| {
                on_notify(event, &callback_tx, &callback_state);
            },
            Config::default().with_follow_symlinks(false),
        ) {
            Ok(watcher) => watcher,
            Err(err) => return Err(self.fail_start(&err, "/")),
        };
        for root in &roots {
            if let Err(err) = watcher.watch(Path::new(root), RecursiveMode::Recursive) {
                drop(watcher);
                return Err(self.fail_start(&err, root));
            }
        }
        let count = roots.len();
        let state = self.state.clone();
        let apply = self.apply.clone();
        let prepare = self.prepare.clone();
        let persist = canonical_persist(self.persist.clone());
        let thread = match thread::Builder::new()
            .name("findit-inotify".into())
            .spawn(move || {
                coalesce(rx, state, roots, apply, prepare, persist, interval);
            }) {
            Ok(thread) => thread,
            Err(err) => {
                drop(watcher);
                self.mark_stopped();
                return Err(err.to_string());
            }
        };
        *lock_mutex(&self.wake) = Some(tx);
        self.state.overflow.store(false, Ordering::Release);
        self.state.need_root_rescan.store(false, Ordering::Release);
        self.state.healthy.store(true, Ordering::Release);
        self.state.watching.store(true, Ordering::Release);
        *running = Some(Running { watcher, thread });
        Ok((count, latency_ms))
    }
    pub fn stop(&self) {
        let mut slot = lock_mutex(&self.running);
        self.state.stop.store(true, Ordering::Release);
        *lock_mutex(&self.wake) = None;
        if let Some(Running { watcher, thread }) = slot.take() {
            drop(watcher);
            let _ = thread.join();
        }
        self.mark_stopped();
    }
    /// Wakes the coalescer so the next loop flushes without waiting out latency.
    pub fn flush_pending(&self) {
        self.state.flush.fetch_add(1, Ordering::AcqRel);
        if let Some(tx) = lock_mutex(&self.wake).as_ref() {
            let _ = tx.try_send(Msg::Flush);
        }
    }
    pub fn flush_sync(&self, timeout_ms: u64) {
        self.flush_pending();
        let target = self.state.flush.load(Ordering::Acquire);
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        while self.is_watching()
            && self.state.flushed.load(Ordering::Acquire) < target
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(5));
        }
    }
    pub fn stats(&self) -> Stats {
        *lock_mutex(&self.state.stats)
    }
    pub fn is_watching(&self) -> bool {
        self.state.watching.load(Ordering::Acquire)
    }
    /// False when start failed or an inotify overflow (`ENOSPC` / queue drop) was seen.
    pub fn is_healthy(&self) -> bool {
        self.state.healthy.load(Ordering::Acquire) && !self.state.overflow.load(Ordering::Acquire)
    }
    pub fn last_event_ms(&self) -> u64 {
        self.state.last.load(Ordering::Acquire)
    }
    pub fn get_cursor(&self, _root: u32) -> Option<Cursor> {
        None
    }
    pub fn set_cursor(&self, _root: u32, _dev: i32, _last_id: u64) {}
    pub fn can_replay_snapshot(&self, _roots: &[Vec<u8>], _table: &[u8]) -> bool {
        false
    }
    #[cfg(test)]
    pub fn history(&self) -> Vec<HistoryEntry> {
        Vec::new()
    }
    fn fail_start(&self, err: &notify::Error, root: &str) -> String {
        self.state.stop.store(true, Ordering::Release);
        *lock_mutex(&self.wake) = None;
        self.mark_stopped();
        if is_enospc(err) {
            self.state.overflow.store(true, Ordering::Release);
            self.state.healthy.store(false, Ordering::Release);
        }
        format_watch_error(root, err)
    }
    fn mark_stopped(&self) {
        self.state.watching.store(false, Ordering::Release);
        self.state.healthy.store(false, Ordering::Release);
    }
}
impl Drop for FsWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}
pub fn can_replay_snapshot(_roots: &[String], _table: &[u8]) -> bool {
    false
}

fn lock_mutex<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|err| err.into_inner())
}

fn coalesce_interval(latency: Option<f64>) -> Duration {
    match latency {
        Some(seconds) if seconds.is_finite() && seconds > 0.0 => {
            Duration::from_millis(((seconds * 1000.0).round() as u64).max(1))
        }
        _ => DEFAULT_COALESCE,
    }
}

fn parse_roots(roots: &[Vec<u8>]) -> Result<Vec<String>, String> {
    roots
        .iter()
        .map(|root| {
            let text =
                std::str::from_utf8(root).map_err(|_| "Linux watcher requires UTF-8 roots")?;
            let path = Path::new(text);
            if !path.is_absolute()
                || !std::fs::symlink_metadata(path)
                    .is_ok_and(|meta| meta.is_dir() && !meta.file_type().is_symlink())
            {
                return Err("watcher root must be an existing absolute directory".into());
            }
            let trimmed = text.trim_end_matches('/');
            Ok(if trimmed.is_empty() {
                "/".to_string()
            } else {
                trimmed.to_string()
            })
        })
        .collect()
}

fn canonical_persist(persist: Option<PathBuf>) -> Option<PathBuf> {
    persist.map(|path| std::fs::canonicalize(&path).unwrap_or(path))
}

fn is_enospc(err: &notify::Error) -> bool {
    match &err.kind {
        notify::ErrorKind::MaxFilesWatch => true,
        notify::ErrorKind::Io(io) => {
            io.raw_os_error() == Some(libc::ENOSPC)
                || io
                    .to_string()
                    .to_ascii_lowercase()
                    .contains("no space left")
        }
        notify::ErrorKind::Generic(msg) => {
            msg.contains("ENOSPC")
                || msg.contains("max_user_watches")
                || msg.to_ascii_lowercase().contains("no space left")
        }
        _ => false,
    }
}

fn format_watch_error(root: &str, err: &notify::Error) -> String {
    if is_enospc(err) {
        format!(
            "Cannot watch {root}: {err}. Raise fs.inotify.max_user_watches (inotify watch limit)."
        )
    } else {
        format!("Cannot watch {root}: {err}. Check directory access and inotify watch limits.")
    }
}

fn on_notify(event: notify::Result<notify::Event>, tx: &mpsc::SyncSender<Msg>, state: &State) {
    if state.stop.load(Ordering::Acquire) {
        return;
    }
    if event
        .as_ref()
        .is_ok_and(|ev| matches!(ev.kind, EventKind::Access(_)))
    {
        lock_mutex(&state.stats).filtered += 1;
        return;
    }
    if event.as_ref().is_ok_and(|ev| ev.need_rescan())
        || event.as_ref().err().is_some_and(is_enospc)
    {
        note_overflow(state);
    }
    lock_mutex(&state.stats).events_received += 1;
    if tx.try_send(Msg::Event(event)).is_err() {
        note_overflow(state);
        lock_mutex(&state.stats).dropped += 1;
    }
}

fn note_overflow(state: &State) {
    state.overflow.store(true, Ordering::Release);
    state.healthy.store(false, Ordering::Release);
    state.need_root_rescan.store(true, Ordering::Release);
}

fn coalesce(
    rx: mpsc::Receiver<Msg>,
    state: Arc<State>,
    roots: Vec<String>,
    apply: Arc<Mutex<Apply>>,
    prepare: Option<PrepareBatch>,
    persist: Option<PathBuf>,
    interval: Duration,
) {
    let mut dirty: BTreeSet<PathBuf> = BTreeSet::new();
    let mut dirty_since: Option<Instant> = None;
    let persist = persist.as_deref();
    loop {
        if state.stop.load(Ordering::Acquire) {
            break;
        }
        let mut flush_now = state.need_root_rescan.load(Ordering::Acquire)
            || state.flush.load(Ordering::Acquire) > state.flushed.load(Ordering::Acquire);
        let wait = if flush_now {
            Duration::ZERO
        } else {
            match dirty_since {
                Some(start) => interval.saturating_sub(start.elapsed()),
                None => Duration::from_secs(1),
            }
        };
        match rx.recv_timeout(wait) {
            Ok(msg) => {
                if handle_msg(msg, &mut dirty, &mut dirty_since, persist, &state) {
                    flush_now = true;
                }
                while let Ok(msg) = rx.try_recv() {
                    if handle_msg(msg, &mut dirty, &mut dirty_since, persist, &state) {
                        flush_now = true;
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if dirty_since.is_some_and(|start| start.elapsed() >= interval) {
                    flush_now = true;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        if state.stop.load(Ordering::Acquire) {
            break;
        }
        if dirty_since.is_some_and(|start| start.elapsed() >= interval)
            || state.need_root_rescan.load(Ordering::Acquire)
        {
            flush_now = true;
        }
        if !flush_now {
            continue;
        }
        if state.need_root_rescan.swap(false, Ordering::AcqRel) {
            for root in &roots {
                dirty.insert(PathBuf::from(root));
            }
            lock_mutex(&state.stats).overflow_rescans += 1;
        }
        if !dirty.is_empty() {
            let retained = !flush_dirty(&mut dirty, &roots, &apply, prepare.as_ref(), &state);
            dirty_since = if retained { Some(Instant::now()) } else { None };
        } else {
            dirty_since = None;
        }
        state
            .flushed
            .store(state.flush.load(Ordering::Acquire), Ordering::Release);
    }
    state.watching.store(false, Ordering::Release);
    state.healthy.store(false, Ordering::Release);
}

/// Returns true when this message asks for an immediate flush.
fn handle_msg(
    msg: Msg,
    dirty: &mut BTreeSet<PathBuf>,
    dirty_since: &mut Option<Instant>,
    persist: Option<&Path>,
    state: &State,
) -> bool {
    match msg {
        Msg::Flush => true,
        Msg::Event(event) => {
            let before = dirty.len();
            ingest(event, dirty, persist, state);
            if dirty.len() > before && dirty_since.is_none() {
                *dirty_since = Some(Instant::now());
            }
            false
        }
    }
}

fn ingest(
    event: notify::Result<notify::Event>,
    dirty: &mut BTreeSet<PathBuf>,
    persist: Option<&Path>,
    state: &State,
) {
    let event = match event {
        Ok(event) if !event.need_rescan() => event,
        Ok(_) => {
            note_overflow(state);
            return;
        }
        Err(err) => {
            if is_enospc(&err) {
                note_overflow(state);
            }
            return;
        }
    };
    if matches!(event.kind, EventKind::Access(_)) {
        lock_mutex(&state.stats).filtered += 1;
        return;
    }
    state
        .last
        .store(findit_core::delta::now_ms(), Ordering::Release);
    let structural = is_structural(event.kind);
    for path in event.paths {
        if excluded(&path, persist) {
            lock_mutex(&state.stats).filtered += 1;
            continue;
        }
        if structural
            && let Some(parent) = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
            && !excluded(parent, persist)
        {
            dirty.insert(parent.to_path_buf());
        }
        dirty.insert(path);
    }
}

fn is_structural(kind: EventKind) -> bool {
    matches!(
        kind,
        EventKind::Create(_) | EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))
    )
}

fn excluded(path: &Path, persist: Option<&Path>) -> bool {
    persist.is_some_and(|root| path.starts_with(root))
}

fn flush_dirty(
    dirty: &mut BTreeSet<PathBuf>,
    roots: &[String],
    apply: &Mutex<Apply>,
    prepare: Option<&PrepareBatch>,
    state: &State,
) -> bool {
    let mut raw = raws_from(dirty, roots);
    if raw.is_empty() {
        dirty.clear();
        return true;
    }
    let before_filter = raw.len();
    let prior = match prepare.map(|prepare| prepare(&mut raw, roots)) {
        Some(BatchPreparation::Wait) => return false,
        Some(BatchPreparation::Drop) => {
            lock_mutex(&state.stats).dropped += raw.len() as u64;
            dirty.clear();
            return true;
        }
        Some(BatchPreparation::Ready(prior)) => Some(prior),
        None => None,
    };
    {
        let mut stats = lock_mutex(&state.stats);
        stats.filtered += before_filter.saturating_sub(raw.len()) as u64;
    }
    let observed = observe(&raw);
    let rescans = vec![false; roots.len()];
    let batch = build_batch(
        &raw,
        roots,
        &rescans,
        BuildOptions {
            observed: Some(&observed),
            prior: prior.as_ref(),
        },
    );
    let borrowed = events(&batch);
    let applied = borrowed.is_empty() || (lock_mutex(apply))(&borrowed);
    let mut stats = lock_mutex(&state.stats);
    if applied {
        stats.batches_applied += 1;
        stats.events_applied += batch.len() as u64;
        stats.coalesced += raw.len().saturating_sub(batch.len()) as u64;
        stats.renames_paired += batch
            .iter()
            .filter(|event| event.op == FsEventOp::RenamedFrom)
            .count() as u64;
        if !batch.is_empty() {
            state
                .last
                .store(findit_core::delta::now_ms(), Ordering::Release);
        }
        drop(stats);
        dirty.clear();
        true
    } else {
        stats.apply_errors += 1;
        false
    }
}

fn raws_from(dirty: &BTreeSet<PathBuf>, roots: &[String]) -> Vec<Raw> {
    use std::os::unix::fs::MetadataExt;
    let mut raw = Vec::with_capacity(dirty.len());
    for path in dirty {
        let Some(text) = path.to_str() else {
            continue;
        };
        let text = if text != "/" {
            text.trim_end_matches('/')
        } else {
            text
        };
        if text.is_empty() {
            continue;
        }
        let Some(root) = root_of(roots, text) else {
            continue;
        };
        let meta = std::fs::symlink_metadata(path).ok();
        let is_root = roots.iter().any(|root| root == text);
        let (flags, inode) = if is_root || meta.as_ref().is_some_and(|meta| meta.is_dir()) {
            (
                flag::MUST_SCAN | flag::IS_DIR,
                meta.as_ref().map_or(0, |m| m.ino()),
            )
        } else if let Some(meta) = meta.as_ref() {
            let kind = if meta.file_type().is_symlink() {
                flag::IS_SYMLINK
            } else {
                flag::IS_FILE
            };
            (flag::MODIFIED | kind, meta.ino())
        } else {
            (flag::REMOVED, 0)
        };
        raw.push(Raw {
            path: text.to_string(),
            flags,
            id: 0,
            root,
            inode,
        });
    }
    raw
}

fn root_of(roots: &[String], path: &str) -> Option<u32> {
    let mut best: Option<(usize, u32)> = None;
    for (index, root) in roots.iter().enumerate() {
        let hit = if root == "/" {
            path.starts_with('/')
        } else {
            path == root
                || path
                    .strip_prefix(root.as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
        };
        if hit && best.is_none_or(|(len, _)| root.len() > len) {
            best = Some((root.len(), index as u32));
        }
    }
    best.map(|(_, index)| index)
}

fn observe(raws: &[Raw]) -> HashMap<String, Observation> {
    use std::os::unix::fs::MetadataExt;
    let mut observed = HashMap::new();
    for raw in raws {
        let clean = if raw.path == "/" {
            raw.path.as_str()
        } else {
            raw.path.trim_end_matches('/')
        };
        if observed.contains_key(clean) {
            continue;
        }
        if let Ok(meta) = std::fs::symlink_metadata(clean) {
            let exact_name = clean == "/" || crate::canonical::exists_exactly(clean.as_bytes());
            observed.insert(
                clean.to_owned(),
                Observation {
                    inode: meta.ino(),
                    exact_name,
                },
            );
        }
    }
    observed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recursive_changes_and_stop_are_observed() {
        let root = tempfile::tempdir().unwrap();
        let batches = Arc::new(AtomicU64::new(0));
        let observed = batches.clone();
        let watcher = FsWatcher::new(
            None,
            Box::new(move |events| {
                if !events.is_empty() {
                    observed.fetch_add(1, Ordering::AcqRel);
                }
                true
            }),
        );
        watcher.flush_pending();
        watcher.stop();
        assert!(!watcher.is_watching());
        watcher
            .start(&[root.path().to_str().unwrap().as_bytes().to_vec()])
            .unwrap();
        assert!(watcher.is_watching());
        assert!(watcher.is_healthy());
        watcher.flush_sync(2000);
        let before = batches.load(Ordering::Acquire);
        std::fs::create_dir(root.path().join("nested")).unwrap();
        std::fs::write(root.path().join("nested/file.txt"), b"test").unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while batches.load(Ordering::Acquire) <= before && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(batches.load(Ordering::Acquire) > before);
        assert!(watcher.is_watching());
        assert!(watcher.is_healthy());
        watcher.stop();
        watcher.stop();
        assert!(!watcher.is_watching());
        assert!(!watcher.is_healthy());
        assert!(!watcher.can_replay_snapshot(&[], &[]));
    }

    #[test]
    fn index_directory_writes_are_not_delivered() {
        let root = tempfile::tempdir().unwrap();
        let index = root.path().join("index");
        std::fs::create_dir(&index).unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let slot = seen.clone();
        let watcher = FsWatcher::new(
            Some(index.clone()),
            Box::new(move |events| {
                slot.lock().unwrap().extend(
                    events
                        .iter()
                        .map(|event| String::from_utf8_lossy(event.path).into_owned()),
                );
                true
            }),
        );
        watcher
            .start(&[root.path().to_str().unwrap().as_bytes().to_vec()])
            .unwrap();
        watcher.flush_sync(1000);
        seen.lock().unwrap().clear();
        std::fs::write(index.join("content.sqlite-wal"), b"wal").unwrap();
        std::fs::write(root.path().join("visible.txt"), b"v").unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let guard = seen.lock().unwrap();
            if guard.iter().any(|path| path.ends_with("visible.txt")) {
                assert!(
                    guard.iter().all(|path| !path.contains("/index")),
                    "index writes leaked: {guard:?}"
                );
                break;
            }
            drop(guard);
            assert!(Instant::now() < deadline, "visible file not observed");
            thread::sleep(Duration::from_millis(20));
        }
        watcher.stop();
    }

    #[test]
    fn flush_sync_does_not_wait_out_a_long_latency() {
        let root = tempfile::tempdir().unwrap();
        let batches = Arc::new(AtomicU64::new(0));
        let observed = batches.clone();
        let watcher = FsWatcher::new(
            None,
            Box::new(move |events| {
                if !events.is_empty() {
                    observed.fetch_add(1, Ordering::AcqRel);
                }
                true
            }),
        )
        .with_latency(Some(30.0));
        watcher
            .start(&[root.path().to_str().unwrap().as_bytes().to_vec()])
            .unwrap();
        std::fs::write(root.path().join("a.txt"), b"a").unwrap();
        let started = Instant::now();
        let deadline = started + Duration::from_secs(2);
        while batches.load(Ordering::Acquire) == 0 && Instant::now() < deadline {
            watcher.flush_sync(200);
            thread::sleep(Duration::from_millis(20));
        }
        assert!(batches.load(Ordering::Acquire) > 0);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "flush_sync waited out the latency interval"
        );
        watcher.stop();
    }

    #[test]
    fn enospc_error_names_the_watch_limit() {
        let limit = notify::Error::new(notify::ErrorKind::MaxFilesWatch);
        let io = notify::Error::io(std::io::Error::from_raw_os_error(libc::ENOSPC));
        for err in [limit, io] {
            let msg = format_watch_error("/data", &err);
            assert!(msg.contains("fs.inotify.max_user_watches"), "{msg}");
            assert!(is_enospc(&err));
        }
        let other = notify::Error::generic("permission denied");
        assert!(!is_enospc(&other));
        assert!(!format_watch_error("/data", &other).contains("fs.inotify.max_user_watches"));
    }
}
