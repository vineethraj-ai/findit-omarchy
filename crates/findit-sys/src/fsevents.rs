//! Darwin FSEvents watcher. The stream is created through the FSEvents API.
//!
//! Engine ownership replaces Zig's Engine-pointer registry/eight-engine cap.
//! The owner supplies pre-pair path/offline policy and indexed prior identities
//! through `PrepareBatch`, cursor publication through `CursorSink`, and live
//! history/compaction through the apply closure. This module owns stream state,
//! coalescing, and cursor persistence without assuming Engine fields.
//! Test builds retain a bounded diagnostic history of structural events.
//! The owner also gates batches on Engine readiness through `BatchPreparation`;
//! waiting retains the raw queue and cursor positions.
//! No Zig allocator/logging APIs are carried over.
//! Pure directory metadata is Modified, NOT skipped, matching the Zig source.
//! Raw paths are UTF-8 Strings as requested; non-UTF-8 FSEvents paths cannot be
//! represented. Public build_batch is pure: filesystem observations are supplied
//! separately in BuildOptions (the watcher gathers them before calling it).
//! Lifecycle is owner-based rather than start(engine): Engine owns FsWatcher.
//! Call stop before dropping the engine captured by the apply closure. Do not
//! invoke blocking stop/flush_sync from that closure (it runs on the loop thread).
pub use crate::fsevents_common::*;

use findit_core::delta::FsEventOp;
use std::{
    collections::HashMap,
    ffi::{CStr, c_void},
    fs,
    io::{self, Write},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    ptr,
    sync::{Arc, Mutex, mpsc},
    thread::{self, JoinHandle},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const FLUSH_NOW: usize = 4096;
const WAIT_READY_MS: u64 = 100;
const PENDING_CAP: usize = 200_000;
/// L-02: a batch the filesystem is already ahead of is held for at most
/// `max(HOLD_MAX_MS, 2 × latency)`, re-checked every `HOLD_RETRY_MS` after a
/// synchronous stream flush pulls in events still inside the latency window.
const HOLD_MAX_MS: u64 = 500;
const HOLD_RETRY_MS: u64 = 20;
const SINCE_NOW: u64 = u64::MAX;
const UTF8: u32 = 0x0800_0100;
#[derive(Default)]
struct Shared {
    cursors: Vec<Cursor>,
    valid: Vec<bool>,
    stats: Stats,
    watching: usize,
    latency_ms: u64,
    last_event_ms: u64,
    #[cfg(test)]
    history: std::collections::VecDeque<HistoryEntry>,
}
#[cfg(test)]
impl Shared {
    fn remember_history(&mut self, entry: HistoryEntry) {
        if self.history.len() == 4096 {
            self.history.pop_front();
        }
        self.history.push_back(entry);
    }
}

fn strip(s: &str) -> &str {
    if s == "/" { s } else { s.trim_end_matches('/') }
}
fn device(path: &str) -> i32 {
    fs::metadata(path).map(|s| s.dev() as i32).unwrap_or(0)
}
fn cursor_for(table: &str, root: &str, dev: i32) -> Option<u64> {
    if dev == 0 {
        return None;
    }
    for line in table.lines() {
        let mut f = line.splitn(3, ' ');
        let d = f.next()?;
        let id = f.next();
        let p = f.next();
        if p != Some(root) {
            continue;
        }
        let id: u64 = id?.parse().ok()?;
        return (d.parse::<i32>().ok()? == dev && id != 0 && id != SINCE_NOW).then_some(id);
    }
    None
}
pub fn can_replay_snapshot(roots: &[String], table: &[u8]) -> bool {
    let Ok(table) = std::str::from_utf8(table) else {
        return false;
    };
    !roots.is_empty()
        && roots.len() <= MAX_ROOTS
        && roots
            .iter()
            .all(|r| cursor_for(table, r, device(r)).is_some())
}
fn save_cursors(dir: &Path, roots: &[String], shared: &Shared) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let tmp = dir.join(format!("{CURSOR_NAME}.tmp"));
    let result = (|| {
        let mut f = io::BufWriter::new(fs::File::create(&tmp)?);
        for (i, c) in shared.cursors.iter().enumerate() {
            if shared.valid[i] && c.last_id != 0 {
                writeln!(f, "{} {} {}", c.dev, c.last_id, roots[i])?;
            }
        }
        f.flush()?;
        drop(f);
        fs::rename(&tmp, dir.join(CURSOR_NAME))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

type Ref = *const c_void;
type Stream = *mut c_void;
type StreamCallback = extern "C" fn(Ref, *mut c_void, usize, *mut c_void, *const u32, *const u64);
type TimerCallback = extern "C" fn(Ref, *mut c_void);
#[repr(C)]
struct Context {
    version: isize,
    info: *mut c_void,
    retain: Option<extern "C" fn(Ref) -> Ref>,
    release: Option<extern "C" fn(Ref)>,
    description: Option<extern "C" fn(Ref) -> Ref>,
}
impl Context {
    fn new(info: *mut c_void) -> Self {
        Self {
            version: 0,
            info,
            retain: None,
            release: None,
            description: None,
        }
    }
}
// Signatures follow the FSEvents and CoreFoundation C ABI.
#[link(name = "CoreServices", kind = "framework")]
unsafe extern "C" {
    fn FSEventStreamCreate(
        arg0: Ref,
        arg1: StreamCallback,
        arg2: *mut Context,
        arg3: Ref,
        arg4: u64,
        arg5: f64,
        arg6: u32,
    ) -> Stream;
    fn FSEventStreamScheduleWithRunLoop(arg0: Stream, arg1: Ref, arg2: Ref);
    fn FSEventStreamStart(arg0: Stream) -> u8;
    fn FSEventStreamStop(arg0: Stream);
    fn FSEventStreamInvalidate(arg0: Stream);
    fn FSEventStreamRelease(arg0: Stream);
    fn FSEventStreamFlushSync(arg0: Stream);
    fn CFRunLoopGetCurrent() -> Ref;
    fn CFRunLoopStop(arg0: Ref);
    fn CFRunLoopRunInMode(arg0: Ref, arg1: f64, arg2: u8) -> i32;
    fn CFRunLoopAddTimer(arg0: Ref, arg1: Ref, arg2: Ref);
    fn CFRunLoopTimerCreate(
        arg0: Ref,
        arg1: f64,
        arg2: f64,
        arg3: usize,
        arg4: isize,
        arg5: TimerCallback,
        arg6: *mut Context,
    ) -> Ref;
    fn CFRunLoopTimerInvalidate(arg0: Ref);
    fn CFAbsoluteTimeGetCurrent() -> f64;
    fn CFStringCreateWithBytes(arg0: Ref, arg1: *const u8, arg2: isize, arg3: u32, arg4: u8)
    -> Ref;
    fn CFStringGetCString(arg0: Ref, arg1: *mut i8, arg2: isize, arg3: u32) -> u8;
    fn CFArrayCreate(arg0: Ref, arg1: *const Ref, arg2: isize, arg3: Ref) -> Ref;
    fn CFArrayGetCount(arg0: Ref) -> isize;
    fn CFArrayGetValueAtIndex(arg0: Ref, arg1: isize) -> Ref;
    fn CFDictionaryGetValue(arg0: Ref, arg1: Ref) -> Ref;
    fn CFNumberGetValue(arg0: Ref, arg1: isize, arg2: *mut i64) -> u8;
    fn CFRelease(arg0: Ref);
    static kCFRunLoopDefaultMode: Ref;
    static kCFTypeArrayCallBacks: u8;
}
fn cf_string(value: &str) -> Ref {
    // SAFETY: bytes remain valid throughout the call; CoreFoundation copies them.
    unsafe { CFStringCreateWithBytes(ptr::null(), value.as_ptr(), value.len() as isize, UTF8, 0) }
}
fn cf_release(value: Ref) {
    if !value.is_null() {
        // SAFETY: callers transfer a non-null owned CF reference exactly once.
        unsafe { CFRelease(value) };
    }
}

enum Command {
    Flush(mpsc::Sender<()>),
    Stop,
}
struct RunningWatcher {
    shared: Arc<Mutex<Shared>>,
    commands: mpsc::Sender<Command>,
    thread: Option<JoinHandle<()>>,
}
impl RunningWatcher {
    pub fn start(
        roots: Vec<String>,
        persist_dir: Option<PathBuf>,
        apply: Apply,
        cursor_sink: Option<CursorSink>,
        prepare: Option<PrepareBatch>,
        latency: Option<f64>,
    ) -> Result<Self, String> {
        if roots.is_empty() || roots.len() > MAX_ROOTS {
            return Err("expected 1..=64 roots".into());
        }
        if roots.iter().any(|r| r.contains(['\n', '\r', '\0'])) {
            return Err("root cannot contain newline or NUL".into());
        }
        let table = persist_dir
            .as_ref()
            .and_then(|d| fs::read_to_string(d.join(CURSOR_NAME)).ok());
        let mut shared = Shared::default();
        let mut rescans = vec![false; roots.len()];
        for (i, root) in roots.iter().enumerate() {
            let dev = device(root);
            let id = table.as_deref().and_then(|t| cursor_for(t, root, dev));
            // Missing whole file matches Zig: an initial walk supplies the baseline.
            rescans[i] = table.is_some() && id.is_none();
            shared.cursors.push(Cursor {
                root_id: i as u32,
                dev,
                last_id: id.unwrap_or(0),
            });
            shared.valid.push(true);
        }
        let shared = Arc::new(Mutex::new(shared));
        let (tx, rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let state = shared.clone();
        let handle = thread::Builder::new()
            .name("findit-fsevents".into())
            .stack_size(4 << 20)
            .spawn(move || {
                let mut worker = Box::new(Worker::new(
                    roots,
                    persist_dir,
                    apply,
                    cursor_sink,
                    prepare,
                    state,
                    rescans,
                ));
                worker.latency = latency;
                worker.run(rx, ready_tx);
            })
            .map_err(|e| e.to_string())?;
        let mut watcher = Self {
            shared,
            commands: tx,
            thread: Some(handle),
        };
        match ready_rx.recv_timeout(Duration::from_secs(10)) {
            Ok(Ok(())) => Ok(watcher),
            Ok(Err(e)) => {
                watcher.stop();
                Err(e)
            }
            Err(e) => {
                watcher.stop();
                Err(e.to_string())
            }
        }
    }
    pub fn stop(&mut self) {
        let _ = self.commands.send(Command::Stop);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}
impl Drop for RunningWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Set the callback before start. The engine may stop and restart this watcher.
pub struct FsWatcher {
    running: Mutex<Option<RunningWatcher>>,
    apply: Arc<Mutex<Apply>>,
    persist: Option<PathBuf>,
    cursor_sink: Option<CursorSink>,
    prepare: Option<PrepareBatch>,
    latency: Option<f64>,
}
impl FsWatcher {
    pub fn new(persist: Option<PathBuf>, apply: Apply) -> Self {
        Self {
            running: Mutex::new(None),
            apply: Arc::new(Mutex::new(apply)),
            persist,
            cursor_sink: None,
            prepare: None,
            latency: None,
        }
    }
    pub fn with_cursor_sink(mut self, sink: CursorSink) -> Self {
        self.cursor_sink = Some(sink);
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
    fn shared(&self) -> Option<Arc<Mutex<Shared>>> {
        self.running
            .lock()
            .unwrap()
            .as_ref()
            .map(|r| r.shared.clone())
    }
    /// Test-only structural history; the apply closure owns durable engine history.
    #[cfg(test)]
    pub fn history(&self) -> Vec<HistoryEntry> {
        self.shared()
            .map(|s| s.lock().unwrap().history.iter().cloned().collect())
            .unwrap_or_default()
    }
}
impl FsWatcher {
    /// Returns the actual started stream count and effective latency in milliseconds.
    pub fn start(&self, roots: &[Vec<u8>]) -> Result<(usize, u64), String> {
        let roots: Vec<String> = roots
            .iter()
            .map(|r| String::from_utf8(r.clone()).map_err(|e| e.to_string()))
            .collect::<Result<_, _>>()?;
        let mut slot = self.running.lock().unwrap();
        if slot.is_some() {
            return Err("watcher already started".into());
        }
        let apply = self.apply.clone();
        let running = RunningWatcher::start(
            roots,
            self.persist.clone(),
            Box::new(move |events| (apply.lock().unwrap())(events)),
            self.cursor_sink.clone(),
            self.prepare.clone(),
            self.latency,
        )?;
        let (cursors, started) = {
            let shared = running.shared.lock().unwrap();
            (shared.cursors.clone(), (shared.watching, shared.latency_ms))
        };
        *slot = Some(running);
        drop(slot);
        if let Some(sink) = &self.cursor_sink {
            for cursor in cursors {
                if cursor.last_id != 0 {
                    sink(cursor);
                }
            }
        }
        Ok(started)
    }
    pub fn stop(&self) {
        let running = self
            .running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(mut running) = running {
            running.stop();
        }
    }
    pub fn flush_sync(&self, timeout_ms: u64) {
        let commands = self
            .running
            .lock()
            .unwrap()
            .as_ref()
            .map(|r| r.commands.clone());
        if let Some(commands) = commands {
            let (tx, rx) = mpsc::channel();
            if commands.send(Command::Flush(tx)).is_ok() {
                let _ = rx.recv_timeout(Duration::from_millis(timeout_ms));
            }
        }
    }
    pub fn stats(&self) -> Stats {
        self.shared()
            .map(|s| s.lock().unwrap().stats)
            .unwrap_or_default()
    }
    pub fn is_watching(&self) -> bool {
        self.shared()
            .is_some_and(|s| s.lock().unwrap().watching != 0)
    }
    pub fn last_event_ms(&self) -> u64 {
        self.shared()
            .map(|s| s.lock().unwrap().last_event_ms)
            .unwrap_or(0)
    }
    pub fn get_cursor(&self, root: u32) -> Option<Cursor> {
        self.shared()
            .and_then(|s| s.lock().unwrap().cursors.get(root as usize).copied())
    }
    pub fn set_cursor(&self, root: u32, dev: i32, last_id: u64) {
        if let Some(s) = self.shared()
            && let Some(c) = s.lock().unwrap().cursors.get_mut(root as usize)
        {
            *c = Cursor {
                root_id: root,
                dev,
                last_id,
            };
        }
    }
    pub fn can_replay_snapshot(&self, roots: &[Vec<u8>], table: &[u8]) -> bool {
        let roots = roots
            .iter()
            .map(|r| std::str::from_utf8(r).map(str::to_owned))
            .collect::<Result<Vec<_>, _>>();
        roots.is_ok_and(|roots| can_replay_snapshot(&roots, table))
    }
}
impl Drop for FsWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

/// What is at each raw event's path now (inode, exact-case name), as
/// `build_batch` and [`ahead_of_events`] take it. Absent paths are omitted.
pub fn observe(raws: &[Raw]) -> HashMap<String, Observation> {
    let mut observed = HashMap::new();
    for r in raws {
        let clean = strip(&r.path);
        if observed.contains_key(clean) {
            continue;
        }
        if let Ok(meta) = fs::symlink_metadata(clean) {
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

struct StreamContext {
    worker: *mut Worker,
    root: u32,
}
struct Worker {
    roots: Vec<String>,
    real: Vec<String>,
    persist: Option<PathBuf>,
    apply: Apply,
    cursor_sink: Option<CursorSink>,
    prepare: Option<PrepareBatch>,
    shared: Arc<Mutex<Shared>>,
    pending: Vec<Raw>,
    rescans: Vec<bool>,
    streams: Vec<Stream>,
    #[allow(clippy::vec_box)] // context pointers are passed to FSEvents and must not move
    contexts: Vec<Box<StreamContext>>,
    runloop: Ref,
    timer: Ref,
    key_path: Ref,
    key_inode: Ref,
    latency: Option<f64>,
    latency_ms: u64,
    /// L-02: when the current pending batch was first held (ms), if held.
    held_since: Option<u64>,
    /// L-02: ask the run loop to `FSEventStreamFlushSync` (outside callbacks).
    sync_flush: bool,
}
impl Worker {
    fn new(
        roots: Vec<String>,
        persist: Option<PathBuf>,
        apply: Apply,
        cursor_sink: Option<CursorSink>,
        prepare: Option<PrepareBatch>,
        shared: Arc<Mutex<Shared>>,
        rescans: Vec<bool>,
    ) -> Self {
        let real = roots
            .iter()
            .map(|r| {
                fs::canonicalize(r)
                    .ok()
                    .and_then(|p| p.into_os_string().into_string().ok())
                    .unwrap_or_else(|| r.clone())
            })
            .collect();
        Self {
            roots,
            real,
            persist,
            apply,
            cursor_sink,
            prepare,
            shared,
            pending: Vec::new(),
            rescans,
            streams: Vec::new(),
            contexts: Vec::new(),
            runloop: ptr::null(),
            timer: ptr::null(),
            key_path: ptr::null(),
            key_inode: ptr::null(),
            latency: None,
            latency_ms: 0,
            held_since: None,
            sync_flush: false,
        }
    }
    fn run(
        &mut self,
        commands: mpsc::Receiver<Command>,
        ready: mpsc::SyncSender<Result<(), String>>,
    ) {
        // SAFETY: invoked on the dedicated thread; loop is used only on that thread.
        self.runloop = unsafe { CFRunLoopGetCurrent() };
        self.key_path = cf_string("path");
        self.key_inode = cf_string("fileID");
        if self.key_path.is_null() || self.key_inode.is_null() {
            let _ = ready.send(Err("cannot allocate FSEvents dictionary keys".into()));
            return;
        }
        for i in 0..self.roots.len() {
            let context = Box::new(StreamContext {
                worker: self as *mut _,
                root: i as u32,
            });
            self.contexts.push(context);
            let id = self.shared.lock().unwrap().cursors[i].last_id;
            let mut st = self.create_stream(i, if id == 0 { SINCE_NOW } else { id });
            if st.is_null() && id != 0 {
                self.rescans[i] = true;
                st = self.create_stream(i, SINCE_NOW);
            }
            if !st.is_null() {
                self.streams.push(st);
            }
        }
        {
            let mut shared = self.shared.lock().unwrap();
            shared.watching = self.streams.len();
            shared.latency_ms = self.latency_ms;
        }
        if self.streams.is_empty() {
            let _ = ready.send(Err("no FSEventStream could start".into()));
            return;
        }
        if self.rescans.iter().any(|r| *r) {
            self.arm();
        }
        let _ = ready.send(Ok(()));
        let mut stopping = false;
        while !stopping {
            // SAFETY: mode is the framework's retained static default mode.
            unsafe { CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.01, 0) };
            if std::mem::take(&mut self.sync_flush) {
                // L-02: deliver the rest of a held burst now instead of a
                // latency later; the retry timer then re-checks the batch.
                for &stream in &self.streams {
                    // SAFETY: as for Command::Flush below (loop thread, not in a callback).
                    unsafe { FSEventStreamFlushSync(stream) };
                }
            }
            while let Ok(command) = commands.try_recv() {
                match command {
                    Command::Stop => {
                        stopping = true;
                        break;
                    }
                    Command::Flush(done) => {
                        for &stream in &self.streams {
                            // SAFETY: live stream owned by this loop, callbacks use stable boxed contexts.
                            unsafe { FSEventStreamFlushSync(stream) };
                        }
                        self.cancel_timer();
                        self.flush(true);
                        let _ = done.send(());
                    }
                }
            }
        }
        // SAFETY: loop belongs to this thread and remains alive until thread exit.
        unsafe { CFRunLoopStop(self.runloop) };
    }
    fn create_stream(&mut self, root: usize, since: u64) -> Stream {
        let path = cf_string(&self.roots[root]);
        if path.is_null() {
            return ptr::null_mut();
        }
        // SAFETY: path is a CFString, array callbacks retain its sole value.
        let array = unsafe {
            CFArrayCreate(
                ptr::null(),
                &path,
                1,
                ptr::addr_of!(kCFTypeArrayCallBacks).cast(),
            )
        };
        cf_release(path);
        if array.is_null() {
            return ptr::null_mut();
        }
        let info = &mut *self.contexts[root] as *mut StreamContext as *mut c_void;
        let mut context = Context::new(info);
        let latency = self.latency.unwrap_or_else(|| {
            std::env::var("FINDIT_FSEVENT_LATENCY")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(FSEVENT_LATENCY_S)
        });
        self.latency_ms = (latency * 1000.) as u64;
        // UseCFTypes | NoDefer | WatchRoot | FileEvents | UseExtendedData.
        // SAFETY: callback ABI matches; boxed context outlives stream and all callbacks.
        let stream = unsafe {
            FSEventStreamCreate(
                ptr::null(),
                stream_callback,
                &mut context,
                array,
                since,
                latency,
                0x1 | 0x2 | 0x4 | 0x10 | 0x40,
            )
        };
        cf_release(array);
        if stream.is_null() {
            return stream;
        }
        // SAFETY: stream and loop are live on this thread, mode is a CFStringRef.
        unsafe { FSEventStreamScheduleWithRunLoop(stream, self.runloop, kCFRunLoopDefaultMode) };
        // SAFETY: newly created and scheduled stream.
        if unsafe { FSEventStreamStart(stream) } == 0 {
            // SAFETY: failed start still leaves an owned stream requiring invalidation.
            unsafe { FSEventStreamInvalidate(stream) };
            // SAFETY: exactly one create reference, no further use of stream.
            unsafe { FSEventStreamRelease(stream) };
            return ptr::null_mut();
        }
        stream
    }
    fn arm(&mut self) {
        self.arm_after(COALESCE_MS);
    }
    fn arm_after(&mut self, delay_ms: u64) {
        if !self.timer.is_null() || self.runloop.is_null() {
            return;
        }
        let mut context = Context::new(self as *mut _ as *mut c_void);
        // SAFETY: clock function takes no arguments.
        let now = unsafe { CFAbsoluteTimeGetCurrent() };
        // SAFETY: worker allocation remains stable; timer invalidated before worker drops.
        self.timer = unsafe {
            CFRunLoopTimerCreate(
                ptr::null(),
                now + delay_ms as f64 / 1000.0,
                0.0,
                0,
                0,
                timer_callback,
                &mut context,
            )
        };
        if !self.timer.is_null() {
            // SAFETY: timer and runloop live on the same dedicated thread.
            unsafe { CFRunLoopAddTimer(self.runloop, self.timer, kCFRunLoopDefaultMode) };
        }
    }
    fn cancel_timer(&mut self) {
        if !self.timer.is_null() {
            // SAFETY: owned timer, invalidation prevents further callbacks.
            unsafe { CFRunLoopTimerInvalidate(self.timer) };
            cf_release(self.timer);
            self.timer = ptr::null();
        }
    }
    /// `force` (synchronous flush, overfull queue) applies even a batch the
    /// filesystem is ahead of: FlushSync already delivered everything pending.
    fn flush(&mut self, force: bool) {
        if self.pending.is_empty() && !self.rescans.iter().any(|r| *r) {
            return;
        }
        let before_filter = self.pending.len();
        let prior = match self
            .prepare
            .as_ref()
            .map(|prepare| prepare(&mut self.pending, &self.real))
        {
            Some(BatchPreparation::Ready(prior)) => Some(prior),
            Some(BatchPreparation::Wait) => {
                if self.pending.len() > PENDING_CAP {
                    self.shared.lock().unwrap().stats.dropped += self.pending.len() as u64;
                    self.pending.clear();
                    self.rescans.fill(true);
                }
                self.arm_after(WAIT_READY_MS);
                return;
            }
            Some(BatchPreparation::Drop) => {
                self.shared.lock().unwrap().stats.dropped += self.pending.len() as u64;
                self.pending.clear();
                self.held_since = None;
                return;
            }
            None => None,
        };
        self.shared.lock().unwrap().stats.filtered +=
            before_filter.saturating_sub(self.pending.len()) as u64;
        let observed = observe(&self.pending);
        if !force && ahead_of_events(&self.pending, &observed) {
            let now = now_ms();
            let since = *self.held_since.get_or_insert(now);
            if now.saturating_sub(since) < HOLD_MAX_MS.max(2 * self.latency_ms) {
                self.shared.lock().unwrap().stats.held += 1;
                self.sync_flush = true;
                self.arm_after(HOLD_RETRY_MS);
                return;
            }
        }
        self.held_since = None;
        let mut batch = build_batch(
            &self.pending,
            &self.real,
            &self.rescans,
            BuildOptions {
                observed: Some(&observed),
                prior: prior.as_ref(),
            },
        );
        self.rescans.fill(false);
        let mut max_id = vec![0; self.roots.len()];
        {
            let mut s = self.shared.lock().unwrap();
            s.stats.coalesced += self.pending.len().saturating_sub(batch.len()) as u64;
            for r in &self.pending {
                max_id[r.root as usize] = max_id[r.root as usize].max(r.id);
                if r.flags & flag::IDS_WRAPPED != 0 {
                    s.valid[r.root as usize] = false;
                }
            }
            for e in &mut batch {
                e.volume_id = s.cursors[e.root_id as usize].dev as u32;
            }
        }
        self.pending.clear();
        let borrowed = events(&batch);
        let mut failed = false;
        let mut start = 0;
        while start < borrowed.len() {
            let mut end = (start + 256).min(borrowed.len());
            if end < borrowed.len() && borrowed[end - 1].op == FsEventOp::RenamedFrom {
                end -= 1;
            }
            let chunk = &borrowed[start..end];
            // No shared-state lock across engine code, which may query watcher stats.
            let ok = (self.apply)(chunk);
            let mut s = self.shared.lock().unwrap();
            if ok {
                s.stats.batches_applied += 1;
                s.stats.events_applied += chunk.len() as u64;
                #[cfg(test)]
                {
                    let mut i = start;
                    while i < end {
                        let e = &batch[i];
                        match e.op {
                            FsEventOp::RenamedFrom
                                if i + 1 < end && batch[i + 1].op == FsEventOp::RenamedTo =>
                            {
                                s.remember_history(HistoryEntry::Rename(
                                    e.path.clone(),
                                    batch[i + 1].path.clone(),
                                ));
                                i += 1;
                            }
                            FsEventOp::Removed | FsEventOp::RenamedFrom => {
                                s.remember_history(HistoryEntry::Delete(e.path.clone()))
                            }
                            FsEventOp::Created | FsEventOp::RenamedTo => {
                                s.remember_history(HistoryEntry::Create(e.path.clone()))
                            }
                            _ => {}
                        }
                        i += 1;
                    }
                }
            } else {
                failed = true;
                s.stats.apply_errors += 1;
            }
            start = end;
        }
        let mut advanced = [None; MAX_ROOTS];
        let mut s = self.shared.lock().unwrap();
        s.stats.renames_paired += batch
            .iter()
            .filter(|e| e.op == FsEventOp::RenamedFrom)
            .count() as u64;
        s.stats.overflow_rescans += batch
            .iter()
            .filter(|e| e.op == FsEventOp::MustRescan)
            .count() as u64;
        if !batch.is_empty() {
            s.last_event_ms = now_ms();
        }
        if !failed {
            for (i, id) in max_id.into_iter().enumerate() {
                if id != 0 && s.valid[i] {
                    s.cursors[i].last_id = id;
                    advanced[i] = Some(s.cursors[i]);
                }
            }
            if let Some(dir) = &self.persist {
                let _ = save_cursors(dir, &self.roots, &s);
            }
        }
        drop(s);
        if let Some(sink) = &self.cursor_sink {
            for cursor in advanced.into_iter().flatten() {
                sink(cursor);
            }
        }
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.cancel_timer();
        for stream in self.streams.drain(..) {
            // SAFETY: stream belongs to this thread, stop prevents more deliveries.
            unsafe { FSEventStreamStop(stream) };
            // SAFETY: unschedules stopped stream before releasing its context storage.
            unsafe { FSEventStreamInvalidate(stream) };
            // SAFETY: releases the sole create reference exactly once.
            unsafe { FSEventStreamRelease(stream) };
        }
        cf_release(self.key_path);
        cf_release(self.key_inode);
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .watching = 0;
    }
}
extern "C" fn stream_callback(
    _: Ref,
    info: *mut c_void,
    num: usize,
    paths: *mut c_void,
    flags: *const u32,
    ids: *const u64,
) {
    // Never unwind through the system's C callback frames.
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if info.is_null() || paths.is_null() || flags.is_null() || ids.is_null() {
            return;
        }
        // SAFETY: info is the boxed StreamContext retained until stream invalidation.
        let context = unsafe { &*(info as *const StreamContext) };
        // SAFETY: callbacks are serialized on the sole runloop thread; no reference spans a runloop call.
        let w = unsafe { &mut *context.worker };
        // SAFETY: UseCFTypes provides an array of num extended dictionaries.
        let count = unsafe { CFArrayGetCount(paths) }.max(0) as usize;
        for i in 0..num.min(count) {
            // SAFETY: i is within the CF array bounds.
            let dict = unsafe { CFArrayGetValueAtIndex(paths, i as isize) };
            if dict.is_null() {
                continue;
            }
            // SAFETY: extended event dictionary and retained string key.
            let path = unsafe { CFDictionaryGetValue(dict, w.key_path) };
            if path.is_null() {
                continue;
            }
            let mut bytes = [0i8; 4096];
            // SAFETY: writable buffer size matches allocation; successful conversion adds NUL.
            if unsafe { CFStringGetCString(path, bytes.as_mut_ptr(), bytes.len() as isize, UTF8) }
                == 0
            {
                continue;
            }
            // SAFETY: successful CFStringGetCString guarantees NUL termination.
            let Ok(path) = unsafe { CStr::from_ptr(bytes.as_ptr()) }.to_str() else {
                continue;
            };
            // SAFETY: dictionary lookup accepts borrowed CF keys and returns a borrowed value.
            let inode_ref = unsafe { CFDictionaryGetValue(dict, w.key_inode) };
            let mut inode = 0i64;
            if !inode_ref.is_null() {
                // SAFETY: fileID is CFNumber; type 4 is kCFNumberSInt64Type.
                unsafe { CFNumberGetValue(inode_ref, 4, &mut inode) };
            }
            // SAFETY: FSEvents guarantees flags/ids arrays have num entries.
            let (flags, id) = unsafe { (*flags.add(i), *ids.add(i)) };
            w.pending.push(Raw {
                path: path.to_owned(),
                flags,
                id,
                root: context.root,
                inode: inode.max(0) as u64,
            });
        }
        w.shared.lock().unwrap().stats.events_received += num.min(count) as u64;
        if w.pending.len() >= FLUSH_NOW {
            w.flush(true);
        } else {
            w.arm();
        }
    }));
    if let Err(err) = result {
        log_callback_panic("stream_callback", err);
    }
}
extern "C" fn timer_callback(timer: Ref, info: *mut c_void) {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if info.is_null() {
            return;
        }
        // SAFETY: worker is boxed and lives until all its timers are invalidated.
        let w = unsafe { &mut *(info as *mut Worker) };
        if w.timer == timer {
            w.timer = ptr::null();
            cf_release(timer);
        }
        w.flush(false);
    }));
    if let Err(err) = result {
        log_callback_panic("timer_callback", err);
    }
}

fn log_callback_panic(callback: &str, err: Box<dyn std::any::Any + Send>) {
    let msg = err
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| err.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("unknown panic");
    let _ = writeln!(io::stderr(), "findit: fsevents {callback} panic: {msg}");
}

#[cfg(test)]
mod tests {
    use super::*;
    fn raw(path: &str, flags: u32, id: u64, inode: u64) -> Raw {
        Raw {
            root: 0,
            path: path.into(),
            flags,
            id,
            inode,
        }
    }
    fn batch(raws: &[Raw]) -> Vec<OwnedEvent> {
        build_batch(raws, &["/r".into()], &[false], BuildOptions::default())
    }
    #[test]
    fn watcher_history_is_bounded_after_10000_events() {
        let shared = Arc::new(Mutex::new(Shared {
            cursors: vec![Cursor {
                root_id: 0,
                dev: 1,
                last_id: 0,
            }],
            valid: vec![true],
            ..Shared::default()
        }));
        let root = "/fixture-watcher-history";
        let mut worker = Worker::new(
            vec![root.into()],
            None,
            Box::new(|_| true),
            None,
            None,
            shared.clone(),
            vec![false],
        );
        for i in 0..10000 {
            worker
                .pending
                .push(raw(&format!("{root}/gone-{i}"), flag::REMOVED, i + 1, 0));
        }
        worker.flush(false);
        let s = shared.lock().unwrap();
        assert_eq!(s.stats.events_applied, 10000);
        assert!(
            s.history.len() <= 4096,
            "watcher history retained {} events",
            s.history.len()
        );
    }

    #[test]
    fn rename_pairing() {
        let b = batch(&[
            raw("/r/a", flag::RENAMED, 10, 77),
            raw("/r/b", flag::RENAMED, 11, 77),
            raw("/r/c", flag::RENAMED, 12, 78),
        ]);
        assert_eq!(
            b.iter().map(|e| e.op).collect::<Vec<_>>(),
            [
                FsEventOp::RenamedFrom,
                FsEventOp::RenamedTo,
                FsEventOp::Removed
            ]
        );
        assert_eq!(b[0].inode, b[1].inode);
        assert_eq!(b[1].path, "/r/b");
    }
    #[test]
    fn drop_collapse() {
        let b = batch(&[
            raw("/r/proj/src", flag::MUST_SCAN, 1, 0),
            raw("/r/proj", flag::KERNEL_DROPPED, 2, 0),
            raw("/r/other", flag::USER_DROPPED, 3, 0),
            raw("/r/other/deep", flag::ROOT_CHANGED, 4, 0),
        ]);
        assert_eq!(b.len(), 2);
        assert_eq!(b[0].path, "/r/proj");
        assert_eq!(b[1].path, "/r/other");
        assert!(b.iter().all(|e| e.op == FsEventOp::MustRescan));
    }
    #[test]
    fn must_rescan_wrapped_and_mount() {
        let b = batch(&[raw("/r/deep", flag::IDS_WRAPPED | flag::MUST_SCAN, 9, 0)]);
        assert_eq!(b.len(), 1);
        assert_eq!(b[0].path, "/r");
        assert_eq!(b[0].event_id, 9);
        assert_eq!(
            batch(&[raw("/r/mnt", flag::MOUNT, 10, 0)])[0].op,
            FsEventOp::MustRescan
        );
    }
    #[test]
    fn history_replay() {
        assert!(batch(&[raw("/r", flag::HISTORY_DONE, 5, 0)]).is_empty());
        assert_eq!(
            batch(&[raw("/r/d", flag::HISTORY_DONE | flag::MUST_SCAN, 6, 0)])[0].op,
            FsEventOp::MustRescan
        );
        let b = build_batch(&[], &["/r/".into()], &[true], BuildOptions::default());
        assert_eq!(b[0].path, "/r");
        assert_eq!(b[0].op, FsEventOp::MustRescan);
        assert_eq!(
            cursor_for("7 42 /r with spaces\n", "/r with spaces", 7),
            Some(42)
        );
        assert_eq!(cursor_for("7 0 /r\n", "/r", 7), None);
        assert_eq!(cursor_for("8 42 /r\n", "/r", 7), None);
    }
    #[test]
    fn pure_dir_meta_is_modified_not_skipped() {
        let b = batch(&[raw("/r/d", flag::IS_DIR | 0x1000, 1, 9)]);
        assert_eq!(b.len(), 1);
        assert_eq!(b[0].op, FsEventOp::Modified);
        assert!(!b[0].is_dir);
    }
    #[test]
    fn destination_first_and_replaced_inode() {
        let mut observed = HashMap::new();
        observed.insert(
            "/r/new".into(),
            Observation {
                inode: 7,
                exact_name: true,
            },
        );
        let b = build_batch(
            &[
                raw("/r/new", flag::RENAMED, 2, 99),
                raw("/r/old", flag::RENAMED, 1, 7),
            ],
            &["/r".into()],
            &[false],
            BuildOptions {
                observed: Some(&observed),
                prior: None,
            },
        );
        assert_eq!(b[0].op, FsEventOp::RenamedFrom);
        assert_eq!(b[1].inode, 7);
    }

    /// L-02 fixture: `alpha.h`/`beta.h` swapped through `temporary.h` on disk.
    /// Returns (root, alpha inode, beta inode, the six raw events in order).
    fn swapped_tree() -> (tempfile::TempDir, String, u64, u64, Vec<Raw>) {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let p = |n: &str| root.join(n).to_str().unwrap().to_owned();
        fs::write(p("alpha.h"), "alpha").unwrap();
        fs::write(p("beta.h"), "beta").unwrap();
        let a = fs::metadata(p("alpha.h")).unwrap().ino();
        let b = fs::metadata(p("beta.h")).unwrap().ino();
        fs::rename(p("alpha.h"), p("temporary.h")).unwrap();
        fs::rename(p("beta.h"), p("alpha.h")).unwrap();
        fs::rename(p("temporary.h"), p("beta.h")).unwrap();
        let f = flag::RENAMED | flag::IS_FILE;
        let raws = [
            ("alpha.h", a),
            ("temporary.h", a),
            ("beta.h", b),
            ("alpha.h", b),
            ("temporary.h", a),
            ("beta.h", a),
        ]
        .iter()
        .enumerate()
        .map(|(i, (n, ino))| Raw {
            root: 0,
            path: p(n),
            flags: f,
            id: i as u64 + 1,
            inode: *ino,
        })
        .collect();
        (tmp, root.to_str().unwrap().to_owned(), a, b, raws)
    }

    /// L-02: every proper prefix of the swap burst (FSEvents split it 2 + 4
    /// in the failing ledger trials) is detected as behind the filesystem;
    /// the complete burst, and the shapes fseventsd delivers whole, are not.
    #[test]
    fn l02_split_swap_burst_is_behind_the_filesystem_until_complete() {
        let (_tmp, _root, _a, _b, raws) = swapped_tree();
        for k in 1..raws.len() {
            let part = &raws[..k];
            assert!(ahead_of_events(part, &observe(part)), "prefix of {k} raws");
        }
        assert!(!ahead_of_events(&raws, &observe(&raws)));
        // Observed delivery shapes: fseventsd merged temporary.h (5 raws), or
        // dropped its second event from the second delivery (2 + 3).
        let five = [&raws[0], &raws[2], &raws[3], &raws[1], &raws[5]].map(Raw::clone);
        assert!(!ahead_of_events(&five, &observe(&five)));
        assert!(ahead_of_events(&raws[..2], &observe(&raws[..2])));
        let late = [&raws[2], &raws[3], &raws[5]].map(Raw::clone);
        let joined: Vec<Raw> = raws[..2].iter().chain(late.iter()).cloned().collect();
        assert!(!ahead_of_events(&joined, &observe(&joined)));
    }

    /// L-02 controls: ordinary complete events are never held.
    #[test]
    fn l02_complete_renames_moves_and_saves_are_not_held() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let p = |n: &str| root.join(n).to_str().unwrap().to_owned();
        let raw = |n: &str, flags: u32, inode: u64| Raw {
            root: 0,
            path: p(n),
            flags,
            id: 1,
            inode,
        };
        let r = flag::RENAMED | flag::IS_FILE;
        fs::write(p("a"), "a").unwrap();
        let a = fs::metadata(p("a")).unwrap().ino();
        fs::rename(p("a"), p("b")).unwrap();
        let one = [raw("a", r, a), raw("b", r, a)];
        assert!(!ahead_of_events(&one, &observe(&one)), "a -> b");
        fs::remove_file(p("b")).unwrap();
        let out = [raw("b", r, a)];
        assert!(!ahead_of_events(&out, &observe(&out)), "moved out (Trash)");
        fs::write(p("doc"), "v1").unwrap();
        fs::write(p("doc.tmp"), "v2").unwrap();
        let t = fs::metadata(p("doc.tmp")).unwrap().ino();
        fs::rename(p("doc.tmp"), p("doc")).unwrap();
        let save = [
            raw("doc.tmp", flag::CREATED | flag::IS_FILE, t),
            raw("doc.tmp", r, t),
            raw("doc", r, t),
        ];
        assert!(!ahead_of_events(&save, &observe(&save)), "atomic save");
        // Not a rename: a recreated path never holds a batch.
        fs::write(p("x"), "1").unwrap();
        let old = fs::metadata(p("x")).unwrap().ino();
        fs::remove_file(p("x")).unwrap();
        fs::write(p("y"), "keep inode busy").unwrap();
        fs::write(p("x"), "2").unwrap();
        let gone = [raw("x", flag::REMOVED | flag::IS_FILE, old)];
        assert!(!ahead_of_events(&gone, &observe(&gone)));
    }

    /// L-02 end to end through the worker: the first delivery of a split swap
    /// is held (not applied), the completed burst is applied as one batch of
    /// three rename pairs, and a hold never outlives its bound or a flush_sync.
    #[test]
    fn l02_worker_holds_a_split_swap_until_the_burst_completes() {
        let (_tmp, root, a, b, raws) = swapped_tree();
        type Applied = Arc<Mutex<Vec<Vec<(FsEventOp, String)>>>>;
        let applied: Applied = Arc::default();
        let shared = Arc::new(Mutex::new(Shared {
            cursors: vec![Cursor::default()],
            valid: vec![true],
            ..Shared::default()
        }));
        let sink = applied.clone();
        let prior: HashMap<String, u64> = HashMap::from([
            (format!("{root}/alpha.h"), a),
            (format!("{root}/beta.h"), b),
        ]);
        let mut worker = Worker::new(
            vec![root.clone()],
            None,
            Box::new(move |events| {
                sink.lock().unwrap().push(
                    events
                        .iter()
                        .map(|e| {
                            (
                                e.op,
                                String::from_utf8_lossy(e.path)
                                    .rsplit('/')
                                    .next()
                                    .unwrap()
                                    .to_owned(),
                            )
                        })
                        .collect(),
                );
                true
            }),
            None,
            Some(Arc::new(move |_, _| BatchPreparation::Ready(prior.clone()))),
            shared.clone(),
            vec![false],
        );
        worker.pending.extend_from_slice(&raws[..2]);
        worker.flush(false);
        assert!(applied.lock().unwrap().is_empty(), "first delivery held");
        assert_eq!(worker.pending.len(), 2, "held events are kept");
        assert!(
            worker.sync_flush,
            "the loop is asked to FlushSync the stream"
        );
        assert_eq!(shared.lock().unwrap().stats.held, 1);
        worker.pending.extend_from_slice(&raws[2..]);
        worker.flush(false);
        let batches = applied.lock().unwrap().clone();
        assert_eq!(batches.len(), 1);
        let renames: Vec<(String, String)> = batches[0]
            .chunks(2)
            .filter(|p| p[0].0 == FsEventOp::RenamedFrom && p[1].0 == FsEventOp::RenamedTo)
            .map(|p| (p[0].1.clone(), p[1].1.clone()))
            .collect();
        let pairs = |v: &[(&str, &str)]| {
            v.iter()
                .map(|(x, y)| (x.to_string(), y.to_string()))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            renames,
            pairs(&[
                ("alpha.h", "temporary.h"),
                ("beta.h", "alpha.h"),
                ("temporary.h", "beta.h")
            ])
        );
        assert!(worker.held_since.is_none());
        // Bounded: an expired hold applies what it has.
        applied.lock().unwrap().clear();
        worker.pending.extend_from_slice(&raws[..2]);
        worker.flush(false);
        assert!(applied.lock().unwrap().is_empty());
        worker.held_since = Some(now_ms() - 60_000);
        worker.flush(false);
        assert_eq!(applied.lock().unwrap().len(), 1, "hold expired");
        // flush_sync (force) never holds.
        applied.lock().unwrap().clear();
        worker.pending.extend_from_slice(&raws[..2]);
        worker.flush(true);
        assert_eq!(applied.lock().unwrap().len(), 1, "forced");
    }
}
