//! `engine/src/engine.zig`: owns the index (snapshot + delta), generations, the
//! walker and maintenance threads, the opened/recents lists and the mutex that
//! serializes searches against writers.
//!
//! # Locking (same as Zig)
//! - `shared` (`Engine.mutex`): index, delta, tags, repo, volumes, opened list,
//!   scope/bookmarks/ignore, rescan queue, fsevents table, frecency store and
//!   the content/semantic handles. Searches hold it for their whole duration.
//! - `message`: status message only.
//! - `walk_lock`: serializes walks (initial, rescans, reindex).
//! - `compact_lock`: serializes compactions.
//! - Lock order: `shared` → store-internal mutexes; never the reverse.
//!   `set_content_enabled`/`set_semantic_enabled` must be called with `shared`
//!   NOT held (the indexer thread takes it).
//!
//! The bodies of the lifecycle methods are implemented in this file; `walk.rs`,
//! `search.rs`, `content_indexer.rs` and `volumes.rs` only touch the fields
//! named here.

use std::fs::File;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;

use findit_core::delta::Delta;
use findit_core::r#gen::Table as GenTable;
use findit_core::history::History;
use findit_core::ignore::{RootIgnoreCache, RuleSet};
use findit_core::index::Index;
use findit_core::repo;
use findit_store::{frecency, semantic};
use findit_sys::{tags, volumes as sysvol};

use crate::content_indexer::ContentIndexer;
use crate::status::{MESSAGE_LEN, StatusCb};
use crate::walk::Job;
use crate::watch::Watcher;

pub const OPENED_CAP: usize = 30;
pub const MAINT_TICK_MS: u64 = 250;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Opened {
    pub path: Vec<u8>,
    pub id: u32,
}

/// `engine.zig:Options` (owned strings; bytes, not UTF-8, because paths are bytes).
#[derive(Clone, Default)]
pub struct Options {
    pub roots: Vec<Vec<u8>>,
    pub exclude_names: Vec<Vec<u8>>,
    pub exclude_paths: Vec<Vec<u8>>,
    pub index_hidden_files: bool,
    /// 0 → 50
    pub max_results: u32,
    /// 0 → 8000
    pub shortlist_max: u32,
    pub status_cb: Option<StatusCb>,
    pub track_tokens: bool,
    pub persist: bool,
    pub app_support_dir: Option<Vec<u8>>,
    pub index_entire_disk: bool,
    pub ignore_file: Option<Vec<u8>>,
    pub bookmark_names: Vec<Vec<u8>>,
    pub bookmark_paths: Vec<Vec<u8>>,
    pub index_tags: bool,
    pub index_semantic: bool,
    pub content_writer: bool,
    pub external_content: bool,
    /// Explicit offline index command requests a structural page check.
    pub verify_content_pages: bool,
    pub index_content: bool,
    pub content_max_bytes: u64,
    pub read_only: bool,
    pub keep_offline_volumes: bool,
    pub include_exts: Vec<Vec<u8>>,
    pub exclude_exts: Vec<Vec<u8>>,
    /// Dev CLI overrides; the frozen C ABI retains its existing defaults.
    pub watcher_latency: Option<f64>,
    pub fake_applier: bool,
}

impl Options {
    pub fn new(roots: Vec<Vec<u8>>) -> Self {
        Self {
            roots,
            index_tags: true,
            ..Self::default()
        }
    }
}

/// `Engine.create` failures (`engine.zig`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineError {
    InvalidArg,
    /// Another persisted writer holds `writer.lock`.
    IndexInUse,
    /// Read-only mode and no usable snapshot.
    NoSnapshot,
    CorruptSnapshot,
    AccessDenied,
    Io,
    Nomem,
}

/// M2-090: per-request overrides for live shared-index clients.
#[derive(Debug, Clone, Default)]
pub struct RequestOverrides {
    /// Canonical absolute roots; `Some(empty)` matches nothing.
    pub scopes: Option<Vec<Vec<u8>>>,
    pub max_results: Option<u32>,
}

/// A superseded query intentionally produced no publishable results.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Canceled;

/// Mutable configuration (`applyConfig`); replaced wholesale on reload.
#[derive(Debug, Clone, Default)]
pub struct Config {
    /// Realpaths, trailing slashes stripped (`dupeRoots`).
    pub roots: Vec<Vec<u8>>,
    pub exclude_names: Vec<Vec<u8>>,
    /// Stripped; plus `$HOME/<home_prefixes>` when a root is `$HOME`.
    pub exclude_paths: Vec<Vec<u8>>,
    /// Lower-cased, leading dot removed, empties dropped (`dupeExts`).
    pub include_exts: Vec<Vec<u8>>,
    pub exclude_exts: Vec<Vec<u8>>,
    pub index_hidden_files: bool,
    pub index_tags: bool,
}

/// `search.Extra`: scope, bookmarks, global `.finditignore` rules.
#[derive(Debug, Default)]
pub struct Extra {
    pub scope: Option<Vec<u8>>,
    pub bookmark_names: Vec<Vec<u8>>,
    pub bookmark_paths: Vec<Vec<u8>>,
    pub ignore: RuleSet,
    /// M2-090: set only while one live-service request holds `shared`.
    pub request_scopes: Option<Vec<Vec<u8>>>,
    pub request_max_results: Option<u32>,
}

impl Extra {
    pub fn bookmark(&self, name: &[u8]) -> Option<&[u8]> {
        self.bookmark_names
            .iter()
            .position(|n| n.as_slice() == name)
            .map(|i| self.bookmark_paths[i].as_slice())
    }
}

/// Coalesced subtree maintenance. A new directory has no old descendants to sweep.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Rescan {
    pub path: Option<Vec<u8>>,
    pub fresh: bool,
}
impl Rescan {
    fn into_job(self) -> Job {
        Job {
            mode: if self.fresh && self.path.is_some() {
                crate::walk::Mode::Populate
            } else {
                crate::walk::Mode::Reconcile
            },
            subtree: self.path,
        }
    }
}

/// Everything protected by `Engine.mutex` in Zig.
pub struct Shared {
    /// Debug-only work counter for semantic resolution regressions.
    #[cfg(debug_assertions)]
    pub semantic_resolution_visits: AtomicU64,
    pub index: Index,
    pub delta: Delta,
    pub tags: tags::Table,
    pub repo: repo::State,
    pub volumes: sysvol::Table,
    pub extra: Extra,
    pub opened: Vec<Opened>,
    pub opened_gen: u64,
    pub opened_count: u32,
    pub opened_sync_ms: i64,
    #[cfg(test)]
    opened_full_syncs: u64,
    #[cfg(test)]
    opened_resolve_visits: usize,
    /// A path of None means every root, always nonfresh.
    pub rescan_queue: Vec<Rescan>,
    /// Opaque FSEvents cursor table persisted in the snapshot.
    pub fsevents_table: Vec<u8>,
    pub frecency: Option<frecency::Store>,
    /// Published pointer the search path reads; opened/closed outside the mutex.
    pub content: Option<Arc<ContentIndexer>>,
    pub semantic: Option<Arc<semantic::Store>>,
    /// Realpaths of the configured roots as `Shared` sees them (same as `Config.roots`,
    /// duplicated here so the walker can read them under one lock).
    pub roots: Vec<Vec<u8>>,
    pub(crate) search_scratch: Option<Box<crate::search::SearchScratch>>,
}

pub struct Engine {
    search_waiting: AtomicU32,
    cancel_before: Arc<AtomicU64>,
    cancel_adhoc_before: Arc<AtomicU64>,
    #[cfg(test)]
    pub(crate) filter_scan_visits: AtomicU64,
    #[cfg(test)]
    pub(crate) sweep_unseen_calls: AtomicU64,
    /// Batches applying live events, including time spent yielding shared.
    pub live_active: AtomicU32,
    pub shared: Mutex<Shared>,
    pub config: Mutex<Config>,
    pub message: Mutex<[u8; MESSAGE_LEN]>,
    pub walk_lock: Mutex<Job>,
    pub compact_lock: Mutex<()>,
    pub gens: GenTable,
    pub history: History,
    pub root_ignores: RootIgnoreCache,
    pub watcher: Box<dyn Watcher>,

    // --- immutable after create ---
    pub persist: bool,
    pub read_only: bool,
    pub external_content: bool,
    /// Explicit offline index command requests a structural page check.
    pub verify_content_pages: bool,
    pub app_support_dir: Option<Vec<u8>>,
    pub max_results: u32,
    pub shortlist_max: u32,
    pub status_cb: Option<StatusCb>,
    /// Held through shutdown, then taken and closed by destroy.
    pub writer_lock: Mutex<Option<File>>,

    // --- reload-mutable scalars (under `shared`) ---
    pub ignore_file: Mutex<Option<Vec<u8>>>,
    // False proves no nonempty global policy has been published. Never reset:
    // readers must take `shared` before the first nonempty replacement begins.
    global_ignore_possible: AtomicBool,
    pub index_entire_disk: AtomicBool,
    pub content_enabled: AtomicBool,
    pub semantic_enabled: AtomicBool,
    missing_embedder_logged: AtomicBool,
    pub content_max_bytes: AtomicU64,

    // --- atomics (status) ---
    pub state: AtomicU32,
    pub last_error: AtomicU32,
    pub stop: AtomicBool,
    pub files_seen: AtomicU64,
    pub files_indexed: AtomicU64,
    pub record_count: AtomicU32,
    pub walk_ns: AtomicU64,
    pub dirs_unreadable: AtomicU32,
    /// Folders listed but not descended because of `walk::MAX_DEPTH`.
    pub dirs_depth_limited: AtomicU32,
    pub snapshot_gen: AtomicU64,
    pub snapshot_bytes: AtomicU64,
    pub compact_count: AtomicU64,
    pub launch_mmap_ns: AtomicU64,
    pub last_fsevent_ms: AtomicU64,
    pub compact_requested: AtomicBool,
    pub reindex_requested: AtomicBool,
    pub walk_active: AtomicU32,
    /// Set at the end of `on_walk_done`. Shutdown uses it to tell a walk that
    /// finished its compact during `join` from one that was stopped first.
    pub walk_settled: AtomicBool,
    pub query_counter: AtomicU64,
    /// Query mutex acquisition only; excludes refresh_body_readers and search work.
    pub search_lock_wait_ns_max: AtomicU64,
    pub search_lock_wait_ns_sum: AtomicU64,
    pub search_count: AtomicU64,
    pub search_recents_refreshes: AtomicU64,
    // Read once at creation. Trace windows never reset the cumulative counters.
    perf_trace: bool,
    perf_trace_max: AtomicU64,
    // Lock order: shared, then this trace-only cursor. Never taken by a query.
    perf_trace_previous: Mutex<PerfCounters>,

    // --- threads ---
    pub walk_thread: Mutex<Option<JoinHandle<()>>>,
    pub maint_thread: Mutex<Option<JoinHandle<()>>>,
    // Allows &self lifecycle APIs to start workers without unsafe Arc recovery.
    self_ref: std::sync::Weak<Engine>,
    cursors: Mutex<Vec<crate::watch::Cursor>>,
    /// M2-090: the live shared-index socket server, when started.
    pub live_service: Mutex<Option<crate::live_service::LiveService>>,
    /// L-09: live paths changed while a walk runs, re-checked when it ends.
    pub(crate) overlap: Mutex<crate::overlap::Log>,
    /// L-09: too many paths changed during a walk to re-check; snapshots carry
    /// no FSEvents cursor until a root walk completes cleanly.
    pub index_diverged: AtomicBool,
    /// Paths re-checked after walks that overlapped live changes (cumulative).
    pub overlap_rechecks: AtomicU64,
    /// Rename paths whose indexed presence disagreed after their batch.
    pub rename_rechecks: AtomicU64,
    /// Set while one muted batch (synthetic re-check events) is applied;
    /// written only under the overlap lock (see `apply_live_with`).
    pub(crate) history_muted: AtomicBool,
    /// M2-104 bug 2: `content.sqlite` failed its health check at open.
    pub content_damaged: AtomicBool,
    /// Damaged content stores discarded and rebuilt by this writer.
    pub content_rebuilds: AtomicU64,
    /// A damaged content store is being replaced: between taking the old
    /// store and installing the new one the engine is not idle.
    content_rebuilding: AtomicBool,
    /// rfrust H1: when a long-lived reader last (re)opened a damaged content
    /// store, so a damaged one is retried at most every
    /// [`BODY_READER_RETRY_MS`] instead of being given up for the session.
    body_reader_retry_ms: AtomicU64,
    /// Long-lived body readers reopened because the writer replaced the file
    /// or SQLite reported it damaged (cumulative; tests and diagnostics).
    pub body_reader_reopens: AtomicU64,
}

/// Minimum interval between reopen attempts of a damaged long-lived reader.
pub const BODY_READER_RETRY_MS: u64 = 2000;

/// Rust-only measurement snapshot. No C ABI or on-disk representation.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PerfCounters {
    pub search_lock_wait_ns_max: u64,
    pub search_lock_wait_ns_sum: u64,
    pub search_count: u64,
    pub search_recents_refreshes: u64,
}

impl Engine {
    /// Coherent with query updates and reset; take snapshots outside hot paths.
    pub fn perf(&self) -> PerfCounters {
        let _shared = self.shared.lock().unwrap();
        self.perf_locked()
    }

    fn perf_locked(&self) -> PerfCounters {
        PerfCounters {
            search_lock_wait_ns_max: self.search_lock_wait_ns_max.load(Ordering::Relaxed),
            search_lock_wait_ns_sum: self.search_lock_wait_ns_sum.load(Ordering::Relaxed),
            search_count: self.search_count.load(Ordering::Relaxed),
            search_recents_refreshes: self.search_recents_refreshes.load(Ordering::Relaxed),
        }
    }

    pub fn reset_perf(&self) {
        let _shared = self.shared.lock().unwrap();
        self.search_lock_wait_ns_max.store(0, Ordering::Relaxed);
        self.search_lock_wait_ns_sum.store(0, Ordering::Relaxed);
        self.search_count.store(0, Ordering::Relaxed);
        self.search_recents_refreshes.store(0, Ordering::Relaxed);
        self.perf_trace_max.store(0, Ordering::Relaxed);
        *self.perf_trace_previous.lock().unwrap() = PerfCounters::default();
    }

    fn take_perf_trace(&self) -> Option<PerfCounters> {
        let _shared = self.shared.lock().unwrap();
        let mut previous = self.perf_trace_previous.lock().unwrap();
        let current = self.perf_locked();
        if current.search_count == previous.search_count {
            return None;
        }
        let delta = PerfCounters {
            search_count: current
                .search_count
                .checked_sub(previous.search_count)
                .unwrap_or(current.search_count),
            search_lock_wait_ns_sum: current
                .search_lock_wait_ns_sum
                .checked_sub(previous.search_lock_wait_ns_sum)
                .unwrap_or(current.search_lock_wait_ns_sum),
            search_lock_wait_ns_max: self.perf_trace_max.swap(0, Ordering::Relaxed),
            search_recents_refreshes: current
                .search_recents_refreshes
                .checked_sub(previous.search_recents_refreshes)
                .unwrap_or(current.search_recents_refreshes),
        };
        *previous = current;
        (delta.search_count != 0).then_some(delta)
    }

    /// `<app_support_dir>/index` as a path (created on demand unless read-only).
    /// `None` when not persisting or the directory cannot be created/opened.
    pub fn snapshot_dir(&self) -> Option<PathBuf> {
        if !self.persist {
            return None;
        }
        let base = self.app_support_dir.as_ref()?;
        let base = findit_core::ignore::strip_slash(base);
        let mut p = PathBuf::from(std::ffi::OsStr::from_bytes(base));
        p.push("index");
        if self.read_only {
            return p.is_dir().then_some(p);
        }
        match std::fs::create_dir_all(&p) {
            Ok(()) => Some(p),
            Err(e) => {
                crate::log_err!("cannot open snapshot dir {}: {e}", p.display());
                None
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Small helpers every module uses (status atomics, message). Lifecycle methods
// (`create`, `destroy`, `maintain`, `compact_now`, `reload_config`, `reindex`,
// `record_open`, `file_info`, `query`, `set_content_enabled`,
// `set_semantic_enabled`, `on_walk_done`, `enqueue_rescan`, ...) live below the
// `// ---- lifecycle ----` marker.

use std::sync::atomic::Ordering;

use crate::status::{Err, IndexState};

impl Engine {
    #[inline]
    pub fn get_state(&self) -> IndexState {
        IndexState::from_u32(self.state.load(Ordering::Acquire))
    }

    #[inline]
    pub fn set_state(&self, s: IndexState) {
        self.state.store(s as u32, Ordering::Release);
    }

    #[inline]
    pub fn set_error(&self, e: Err) {
        self.last_error.store(e as u32, Ordering::Release);
    }

    #[inline]
    pub fn stopping(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    /// `setMessage`: truncated to 159 bytes + NUL.
    pub fn set_message(&self, msg: &str) {
        let mut m = self.message.lock().unwrap();
        m.fill(0);
        let bytes = msg.as_bytes();
        let n = bytes.len().min(MESSAGE_LEN - 1);
        m[..n].copy_from_slice(&bytes[..n]);
    }

    pub fn message_str(&self) -> String {
        let m = self.message.lock().unwrap();
        let end = m.iter().position(|&b| b == 0).unwrap_or(MESSAGE_LEN);
        String::from_utf8_lossy(&m[..end]).into_owned()
    }

    pub fn is_done(&self) -> bool {
        matches!(self.get_state(), IndexState::Ready | IndexState::Error)
    }

    /// Current configured roots (realpaths, stripped).
    pub fn roots(&self) -> Vec<Vec<u8>> {
        self.config.lock().unwrap().roots.clone()
    }

    pub(crate) fn global_ignore_snapshot(&self) -> RuleSet {
        if self.global_ignore_possible.load(Ordering::Acquire) {
            self.shared.lock().unwrap().extra.ignore.clone()
        } else {
            RuleSet::new()
        }
    }
}

// ---- lifecycle ----

use crate::status::Status;
use findit_core::ignore::strip_slash;
use findit_core::snapshot;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::time::{Duration, Instant};

fn byte_path(bytes: &[u8]) -> &Path {
    Path::new(std::ffi::OsStr::from_bytes(bytes))
}

fn config_from(opts: &Options) -> Config {
    let roots: Vec<Vec<u8>> = opts
        .roots
        .iter()
        .map(|p| {
            let stripped = strip_slash(p);
            std::fs::canonicalize(byte_path(stripped))
                .map(|p| strip_slash(p.as_os_str().as_bytes()).to_vec())
                .unwrap_or_else(|_| stripped.to_vec())
        })
        .collect();
    let mut exclude_paths: Vec<Vec<u8>> = opts
        .exclude_paths
        .iter()
        .map(|p| strip_slash(p).to_vec())
        .collect();
    if let Some(home) = crate::env::get("HOME") {
        let home = strip_slash(&home);
        if roots.iter().any(|r| strip_slash(r) == home) {
            for prefix in crate::walk::HOME_PREFIXES {
                let mut p = home.to_vec();
                p.push(b'/');
                p.extend_from_slice(prefix);
                exclude_paths.push(p);
            }
        }
    }
    fn extensions(src: &[Vec<u8>]) -> Vec<Vec<u8>> {
        src.iter()
            .filter_map(|raw| {
                let s = raw.strip_prefix(b".").unwrap_or(raw);
                (!s.is_empty()).then(|| s.to_ascii_lowercase())
            })
            .collect()
    }
    Config {
        roots,
        exclude_paths,
        exclude_names: opts.exclude_names.clone(),
        include_exts: extensions(&opts.include_exts),
        exclude_exts: extensions(&opts.exclude_exts),
        index_hidden_files: opts.index_hidden_files,
        index_tags: opts.index_tags,
    }
}

fn extra_from(opts: &Options) -> Result<Extra, EngineError> {
    let mut ignore = RuleSet::new();
    if let Some(path) = &opts.ignore_file
        && let Err(err) = ignore.load_file(byte_path(path))
    {
        crate::log_warn!("ignore file {}: {err}", String::from_utf8_lossy(path));
    }
    let n = opts.bookmark_names.len().min(opts.bookmark_paths.len());
    Ok(Extra {
        scope: None,
        bookmark_names: opts.bookmark_names[..n].to_vec(),
        bookmark_paths: opts.bookmark_paths[..n]
            .iter()
            .map(|p| strip_slash(p).to_vec())
            .collect(),
        ignore,
        request_scopes: None,
        request_max_results: None,
    })
}

#[derive(Debug, Clone)]
pub struct FileInfo {
    pub id: u32,
    pub kind: findit_core::index::Kind,
    pub flags: u32,
    pub size: u64,
    pub mtime_ns: i64,
    pub inode: u64,
    pub path: Vec<u8>,
}

impl Engine {
    pub fn create(opts: Options) -> Result<Arc<Self>, EngineError> {
        if opts.roots.is_empty() && !opts.read_only {
            return Err(EngineError::InvalidArg);
        }
        let persist = (opts.persist || opts.read_only) && opts.app_support_dir.is_some();
        let config = config_from(&opts);
        let extra = extra_from(&opts)?;
        let global_ignore_possible = !extra.ignore.is_empty();
        let dir = opts.app_support_dir.as_deref().map(byte_path);
        let watcher_dir = dir.as_ref().map(|d| d.join("index"));
        let writer_lock = if persist && !opts.read_only {
            let dir = dir.ok_or(EngineError::Io)?;
            std::fs::create_dir_all(dir).map_err(|_| EngineError::Io)?;
            let file = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(dir.join("writer.lock"))
                .map_err(|_| EngineError::Io)?;
            if !findit_sys::lock::try_exclusive(&file).map_err(|_| EngineError::Io)? {
                return Err(EngineError::IndexInUse);
            }
            Some(file)
        } else {
            None
        };
        let frecency = if opts.read_only {
            frecency::Store::open_read_only(dir)
        } else {
            frecency::Store::open(dir, opts.persist)
        }
        .map_err(|e| {
            crate::log_warn!("frecency store unavailable: {e:?}");
        })
        .ok();
        let roots = config.roots.clone();
        let mut index = Index::new();
        if opts.track_tokens {
            index.token_set = Some(std::collections::HashSet::new());
        }
        let e = Arc::new_cyclic(|weak| Self {
            shared: Mutex::new(Shared {
                #[cfg(debug_assertions)]
                semantic_resolution_visits: AtomicU64::new(0),
                index,
                delta: Delta::new(),
                tags: tags::Table::new(),
                repo: repo::State::new(),
                volumes: sysvol::Table::init(opts.keep_offline_volumes),
                extra,
                opened: Vec::new(),
                opened_gen: 0,
                opened_count: 0,
                opened_sync_ms: 0,
                #[cfg(test)]
                opened_full_syncs: 0,
                #[cfg(test)]
                opened_resolve_visits: 0,
                rescan_queue: Vec::new(),
                fsevents_table: Vec::new(),
                frecency,
                content: None,
                semantic: None,
                roots,
                search_scratch: Some(Box::default()),
            }),
            config: Mutex::new(config),
            message: Mutex::new([0; MESSAGE_LEN]),
            walk_lock: Mutex::new(Job::default()),
            compact_lock: Mutex::new(()),
            gens: GenTable::new(),
            history: History::init(findit_core::history::DEFAULT_CAP),
            root_ignores: RootIgnoreCache::default(),
            watcher: Box::new(crate::fsevents::EngineWatcher::new(
                watcher_dir,
                weak.clone(),
                opts.watcher_latency,
                opts.fake_applier,
            )),
            persist,
            read_only: opts.read_only,
            external_content: opts.external_content,
            verify_content_pages: opts.verify_content_pages,
            app_support_dir: opts.app_support_dir.clone(),
            max_results: if opts.max_results == 0 {
                50
            } else {
                opts.max_results
            },
            shortlist_max: if opts.shortlist_max == 0 {
                8000
            } else {
                opts.shortlist_max
            },
            status_cb: opts.status_cb.clone(),
            writer_lock: Mutex::new(writer_lock),
            ignore_file: Mutex::new(opts.ignore_file.clone()),
            global_ignore_possible: AtomicBool::new(global_ignore_possible),
            index_entire_disk: AtomicBool::new(opts.index_entire_disk),
            content_enabled: AtomicBool::new(opts.index_content),
            semantic_enabled: AtomicBool::new(opts.index_semantic && opts.index_content),
            missing_embedder_logged: AtomicBool::new(false),
            content_max_bytes: AtomicU64::new(opts.content_max_bytes),
            state: AtomicU32::new(0),
            last_error: AtomicU32::new(0),
            stop: AtomicBool::new(false),
            files_seen: AtomicU64::new(0),
            files_indexed: AtomicU64::new(0),
            record_count: AtomicU32::new(0),
            walk_ns: AtomicU64::new(0),
            dirs_unreadable: AtomicU32::new(0),
            dirs_depth_limited: AtomicU32::new(0),
            snapshot_gen: AtomicU64::new(0),
            snapshot_bytes: AtomicU64::new(0),
            compact_count: AtomicU64::new(0),
            launch_mmap_ns: AtomicU64::new(0),
            last_fsevent_ms: AtomicU64::new(0),
            compact_requested: AtomicBool::new(false),
            reindex_requested: AtomicBool::new(false),
            walk_active: AtomicU32::new(0),
            walk_settled: AtomicBool::new(false),
            search_waiting: AtomicU32::new(0),
            cancel_before: Arc::new(AtomicU64::new(0)),
            cancel_adhoc_before: Arc::new(AtomicU64::new(0)),
            #[cfg(test)]
            filter_scan_visits: AtomicU64::new(0),
            #[cfg(test)]
            sweep_unseen_calls: AtomicU64::new(0),
            live_active: AtomicU32::new(0),
            query_counter: AtomicU64::new(0),
            search_lock_wait_ns_max: AtomicU64::new(0),
            search_lock_wait_ns_sum: AtomicU64::new(0),
            search_count: AtomicU64::new(0),
            search_recents_refreshes: AtomicU64::new(0),
            perf_trace: std::env::var_os("FINDIT_PERF_TRACE").is_some(),
            perf_trace_max: AtomicU64::new(0),
            perf_trace_previous: Mutex::new(PerfCounters::default()),
            walk_thread: Mutex::new(None),
            maint_thread: Mutex::new(None),
            self_ref: weak.clone(),
            cursors: Mutex::new(Vec::new()),
            live_service: Mutex::new(None),
            overlap: Mutex::new(crate::overlap::Log::default()),
            index_diverged: AtomicBool::new(false),
            overlap_rechecks: AtomicU64::new(0),
            rename_rechecks: AtomicU64::new(0),
            history_muted: AtomicBool::new(false),
            content_damaged: AtomicBool::new(false),
            content_rebuilds: AtomicU64::new(0),
            content_rebuilding: AtomicBool::new(false),
            body_reader_retry_ms: AtomicU64::new(0),
            body_reader_reopens: AtomicU64::new(0),
        });
        crate::volumes::load(&e, &mut e.shared.lock().unwrap());
        if opts.read_only {
            if !persist {
                return Err(EngineError::NoSnapshot);
            }
            if e.load_snapshot().is_none() {
                return Err(
                    if e.last_error.load(Ordering::Acquire) == Err::CorruptSnapshot as u32 {
                        EngineError::CorruptSnapshot
                    } else {
                        EngineError::NoSnapshot
                    },
                );
            }
            // Read-only engines have no maintenance thread; publish the exact
            // recents list before reporting idle, without making a query scan.
            e.refresh_recents_on_tick();
            if opts.roots.is_empty() {
                e.roots_from_snapshot();
            }
            crate::volumes::mark_read_only(&e);
            for root in e.roots() {
                e.root_ignores.reload(&root);
            }
            if opts.content_writer && opts.index_content {
                if opts.index_semantic {
                    e.open_semantic(false, true);
                }
                e.open_content(false, true);
            } else if opts.index_content {
                e.open_content(true, true);
            }
            return Ok(e);
        }
        let mut job = Job::default();
        let mut need_walk = true;
        if persist {
            e.prepare_snapshot_roots()
                .map_err(|_| EngineError::AccessDenied)?;
            if let Some(replayable) = e.load_snapshot() {
                job.mode = crate::walk::Mode::Reconcile;
                need_walk = !replayable;
                if replayable {
                    e.set_message(&format!(
                        "snapshot gen {} mapped; watcher catches up",
                        e.snapshot_gen.load(Ordering::Acquire)
                    ));
                }
            }
        }
        // L-08 startup log contract (docs/CLI.md "Startup log order"): the
        // watcher is armed, and its `fsevents: watching …` (or `watcher not
        // started`) line logged, before the startup walk is spawned, so that
        // line always precedes `walk done` and no change made between the end
        // of the walk and the start of watching can be missed.
        if let Some(dir) = e.snapshot_dir()
            && let Err(err) = e.history.open(&dir)
        {
            crate::log_warn!(
                "fsevents: history.log unavailable under {}: {err}",
                dir.display()
            );
        }
        if let Err(err) = e.watcher.start(&e.roots()) {
            crate::log_warn!("fsevents: watcher not started: {err}");
        }
        if need_walk {
            e.set_message(if job.mode == crate::walk::Mode::Full {
                "starting full"
            } else {
                "starting reconcile"
            });
            *e.walk_lock.lock().unwrap() = job;
            e.walk_active.fetch_add(1, Ordering::AcqRel);
            let worker = e.clone();
            match std::thread::Builder::new()
                .stack_size(8 << 20)
                .spawn(move || crate::walk::run(worker))
            {
                Ok(handle) => *e.walk_thread.lock().unwrap() = Some(handle),
                Err(_) => {
                    e.walk_active.fetch_sub(1, Ordering::AcqRel);
                    e.watcher.stop();
                    return Err(EngineError::Io);
                }
            }
        }
        let worker = e.clone();
        *e.maint_thread.lock().unwrap() = std::thread::Builder::new()
            .stack_size(8 << 20)
            .spawn(move || worker.maintain())
            .ok();
        if e.external_content {
            e.refresh_body_readers();
        } else {
            if opts.index_semantic && opts.index_content {
                e.open_semantic(false, persist);
            }
            if opts.index_content {
                e.open_content(false, persist);
            }
        }
        Ok(e)
    }

    fn open_semantic(&self, read_only: bool, persist: bool) {
        let Some(embedder) = semantic::embedder() else {
            if !self.missing_embedder_logged.swap(true, Ordering::Relaxed) {
                crate::log_info!("semantic: no embedder registered; sem: is unavailable");
            }
            return;
        };
        let dir = self.app_support_dir.as_deref().map(byte_path);
        let result = if read_only {
            let Some(dir) = dir else { return };
            semantic::Store::open_read_only_mode(dir, embedder.dim, self.body_reader_mode())
        } else {
            semantic::Store::open(dir, persist, embedder.dim)
        };
        match result {
            Ok(store) => {
                let mut sh = self.shared.lock().unwrap();
                if sh.semantic.is_none() {
                    sh.semantic = Some(Arc::new(store));
                }
            }
            Err(err) => crate::log_warn!("semantic: index unavailable: {err:?}"),
        }
    }

    /// Folders the walk could not open (flagged unreadable; their contents
    /// are not indexed): the exact count and up to `sample` paths. Scans the
    /// index, so it is for status and end-of-walk reporting, not per query.
    pub fn unreadable_dirs(&self, sample: usize) -> (u32, Vec<Vec<u8>>) {
        use findit_core::index::Kind;
        let sh = self.shared.lock().unwrap();
        let (mut n, mut paths) = (0u32, Vec::new());
        for id in 1..=sh.index.count() {
            if let Some(r) = sh.index.get(id)
                && matches!(r.kind, Kind::Dir | Kind::Package)
                && r.flags & crate::walk::UNREADABLE != 0
            {
                n += 1;
                if paths.len() < sample
                    && let Ok(p) = sh.index.path_alloc(id)
                {
                    paths.push(p);
                }
            }
        }
        (n, paths)
    }

    /// `<app support>/index/content.sqlite`, when persisted.
    fn content_db_path(&self) -> Option<PathBuf> {
        let dir = self.app_support_dir.as_deref().map(byte_path)?;
        Some(dir.join("index").join(findit_store::content::DB_NAME))
    }

    /// Whether `content:` answers are unavailable because the store is damaged
    /// (found at open, or reported by SQLite since).
    pub fn content_is_damaged(&self) -> bool {
        self.content_damaged.load(Ordering::Acquire)
            || self
                .shared
                .lock()
                .unwrap()
                .content
                .as_ref()
                .is_some_and(|c| c.is_corrupt())
    }

    // Kept separate from coverage: a structurally healthy store may be
    // partial while a walk is running. No SQLite access on the status poll.
    fn content_health(&self, sh: &Shared) -> u32 {
        if self.content_damaged.load(Ordering::Acquire)
            || sh.content.as_ref().is_some_and(|c| c.is_corrupt())
        {
            3
        } else if self.content_rebuilding.load(Ordering::Acquire)
            || sh.content.as_ref().is_some_and(|c| c.is_repairing())
        {
            2
        } else if sh.content.is_some() {
            1
        } else if self.content_enabled.load(Ordering::Acquire) {
            0
        } else {
            4
        }
    }

    /// Persisted coverage of the content store (`None`: no content store, or
    /// one from an older writer, which is treated as complete).
    pub fn content_coverage(&self) -> Option<findit_store::content::Coverage> {
        let content = self.shared.lock().unwrap().content.clone();
        content.and_then(|c| c.coverage())
    }

    /// `findit status`'s `content_index`: `damaged`, `unavailable` (no
    /// content store), `partial` or `ok`. Shared by the snapshot CLI and the
    /// live service (rfrust L4).
    pub fn content_index_state(&self) -> &'static str {
        let health = self.content_health(&self.shared.lock().unwrap());
        match health {
            3 => "damaged",
            2 => "repairing",
            1 if self.content_is_partial() => "partial",
            1 => "ok",
            _ => "unavailable",
        }
    }

    /// Whether `content:` answers may be missing bodies because a content run
    /// was interrupted or is still in progress.
    pub fn content_is_partial(&self) -> bool {
        self.content_coverage() == Some(findit_store::content::Coverage::Partial)
    }

    /// Discards a damaged content database (it is derived from the files and
    /// rebuilt by the next scan) and reports it through the status message.
    fn discard_damaged_content(&self, db: &Path, reason: &str) {
        crate::log_warn!(
            "content: {} is damaged ({reason}); discarding it and re-indexing bodies",
            db.display()
        );
        if let Err(err) = findit_store::health::discard(db) {
            crate::log_err!("content: cannot remove damaged {}: {err}", db.display());
            self.content_damaged.store(true, Ordering::Release);
            return;
        }
        self.content_rebuilds.fetch_add(1, Ordering::AcqRel);
        self.content_damaged.store(false, Ordering::Release);
        self.set_message("content index was damaged; rebuilding it");
    }

    /// Content writer (this engine's maintain tick, or the helper before a
    /// scan): replaces a store SQLite reported damaged while open.
    pub fn rebuild_content_if_damaged(&self) {
        if self.external_content {
            return;
        }
        let damaged = self
            .shared
            .lock()
            .unwrap()
            .content
            .as_ref()
            .is_some_and(|c| c.is_corrupt() && !c.read_only);
        if !damaged {
            return;
        }
        self.content_rebuilding.store(true, Ordering::Release);
        let old = self.shared.lock().unwrap().content.take();
        if let Some(old) = old {
            old.close();
        }
        if let Some(db) = self.content_db_path()
            && self.persist
        {
            self.discard_damaged_content(&db, "SQLite reported corruption");
        }
        self.open_content(false, self.persist);
        // A new store re-indexes every body.
        if let Some(content) = &self.shared.lock().unwrap().content {
            content.request_scan();
        }
        self.content_rebuilding.store(false, Ordering::Release);
    }

    /// How read-only body stores are opened: the app's long-lived readers of
    /// the helper's stores lock and follow the writer (`Shared`); a one-shot
    /// read-only engine (the CLI) leaves the directory untouched (`Snapshot`,
    /// L-01). rfrust H1.
    fn body_reader_mode(&self) -> findit_store::ro::Mode {
        if self.external_content && !self.read_only {
            findit_store::ro::Mode::Shared
        } else {
            findit_store::ro::Mode::Snapshot
        }
    }

    fn open_content(&self, read_only: bool, persist: bool) {
        let Some(engine) = self.self_ref.upgrade() else {
            return;
        };
        if let Some(db) = self.content_db_path()
            && (read_only || persist)
            && let findit_store::health::DbHealth::Corrupt(reason) =
                findit_store::health::check_mode(&db, self.body_reader_mode())
        {
            if read_only {
                crate::log_warn!(
                    "content: {} is damaged ({reason}); content: filters are unavailable until Findit rebuilds it",
                    db.display()
                );
                self.content_damaged.store(true, Ordering::Release);
                return;
            }
            // rfrust M1: a cheap verdict is confirmed before the store is
            // discarded. Another process with the file open (the app's
            // reader, a CLI, a second writer) means the verdict may describe
            // a file in motion; a full read must agree otherwise.
            match findit_sys::lock::sqlite_open_elsewhere(&db) {
                Ok(false) => match findit_store::health::deep_check(&db) {
                    findit_store::health::DbHealth::Corrupt(confirmed) => {
                        self.discard_damaged_content(&db, &confirmed)
                    }
                    _ => crate::log_warn!(
                        "content: {} looked damaged ({reason}) but passed a full check; keeping it",
                        db.display()
                    ),
                },
                Ok(true) => crate::log_warn!(
                    "content: {} looked damaged ({reason}) while another process has it open; not discarding it",
                    db.display()
                ),
                Err(err) => crate::log_warn!(
                    "content: {} looked damaged ({reason}); cannot confirm no other connection ({err}); not discarding it",
                    db.display()
                ),
            }
        }
        let dir = self.app_support_dir.as_deref().map(byte_path);
        let result = if read_only {
            let Some(dir) = dir else { return };
            ContentIndexer::open_read_only(engine, dir, self.body_reader_mode())
        } else {
            ContentIndexer::open(
                engine,
                dir,
                persist,
                self.content_max_bytes.load(Ordering::Acquire),
            )
        };
        match result {
            Ok(content) => {
                if read_only {
                    // A store that opens healthy clears an earlier verdict.
                    self.content_damaged.store(false, Ordering::Release);
                }
                let mut sh = self.shared.lock().unwrap();
                if sh.content.is_none() {
                    sh.content = Some(content);
                } else {
                    drop(sh);
                    content.close();
                }
            }
            Err(err) => crate::log_warn!("content: index unavailable: {err:?}"),
        }
    }

    pub fn set_semantic_enabled(&self, on: bool) {
        if self.read_only {
            return;
        }
        let (already, restart) = {
            let sh = self.shared.lock().unwrap();
            (
                sh.semantic.is_some(),
                sh.content.is_some() && !self.external_content,
            )
        };
        if on == already {
            return;
        }
        if restart {
            self.set_content_enabled(false);
        }
        if on {
            self.open_semantic(self.external_content, self.persist);
        } else {
            self.shared.lock().unwrap().semantic = None;
        }
        if restart {
            self.set_content_enabled(true);
        }
    }

    pub fn set_content_enabled(&self, on: bool) {
        if self.read_only {
            return;
        }
        if self.shared.lock().unwrap().content.is_some() == on {
            return;
        }
        if on {
            self.open_content(self.external_content, self.persist);
        } else {
            let old = self.shared.lock().unwrap().content.take();
            if let Some(old) = old {
                old.close();
            }
        }
    }

    pub fn refresh_body_readers(&self) {
        if !self.external_content {
            return;
        }
        // rfrust H1: a long-lived reader of the helper's stores reopens a
        // store the helper discarded and recreated (new inode), and retries
        // one SQLite reported damaged, instead of reading the unlinked file
        // or giving up `content:` for the session.
        let now = findit_core::delta::now_ms();
        let retry_due = now.saturating_sub(self.body_reader_retry_ms.load(Ordering::Acquire))
            >= BODY_READER_RETRY_MS;
        let (content, semantic) = {
            let sh = self.shared.lock().unwrap();
            (sh.content.clone(), sh.semantic.clone())
        };
        let mut reopened = false;
        if let Some(content) = content
            && content.read_only
            && (content.store().replaced_on_disk() || (content.is_corrupt() && retry_due))
        {
            let mut sh = self.shared.lock().unwrap();
            if sh
                .content
                .as_ref()
                .is_some_and(|c| Arc::ptr_eq(c, &content))
            {
                sh.content = None;
            }
            drop(sh);
            content.close();
            reopened = true;
        }
        if let Some(semantic) = semantic
            && semantic.read_only
            && semantic.replaced_on_disk()
        {
            let mut sh = self.shared.lock().unwrap();
            if sh
                .semantic
                .as_ref()
                .is_some_and(|s| Arc::ptr_eq(s, &semantic))
            {
                sh.semantic = None;
            }
            reopened = true;
        }
        if reopened {
            self.body_reader_reopens.fetch_add(1, Ordering::AcqRel);
        }
        let content_on = self.content_enabled.load(Ordering::Acquire);
        let waiting = content_on
            && !retry_due
            && self.content_damaged.load(Ordering::Acquire)
            && self.shared.lock().unwrap().content.is_none();
        self.set_semantic_enabled(self.semantic_enabled.load(Ordering::Acquire));
        if !waiting {
            let was_open = self.shared.lock().unwrap().content.is_some();
            self.set_content_enabled(content_on);
            if content_on && !was_open {
                self.body_reader_retry_ms.store(now, Ordering::Release);
            }
        }
    }

    pub fn destroy(self: &Arc<Self>) {
        // Set stop first so worker threads observe shutdown before teardown proceeds.
        self.stop.store(true, Ordering::Release);
        let active_at_entry = self.walk_active.load(Ordering::Acquire) != 0
            || self.reindex_requested.load(Ordering::Acquire);
        let shared_poisoned = self.shared.is_poisoned();
        // Stop serving clients first: no client can observe a half-destroyed
        // engine, and the socket file disappears before the writer lock.
        let service = self
            .live_service
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(service) = service {
            service.stop();
        }
        if self.read_only {
            let content = self
                .shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .content
                .take();
            if let Some(content) = content {
                content.close();
            }
            let mut sh = self
                .shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            sh.semantic = None;
            if let Some(scratch) = sh.search_scratch.as_mut() {
                scratch.clear_caches();
            }
        }
        if self.persist && !self.read_only && self.get_state() == IndexState::Ready {
            self.watcher.flush_sync(1500);
        }
        let incomplete_at_stop = {
            let sh = self
                .shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            active_at_entry
                || self.walk_active.load(Ordering::Acquire) != 0
                || !sh.rescan_queue.is_empty()
                || self.reindex_requested.load(Ordering::Acquire)
        };
        self.watcher.stop();
        if let Some(thread) = self
            .walk_thread
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            let _ = thread.join();
        }
        if let Some(thread) = self
            .maint_thread
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            let _ = thread.join();
        }
        let content = self
            .shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .content
            .take();
        if let Some(content) = content {
            content.close();
        }
        let dirty = {
            let mut sh = self
                .shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            sh.semantic = None;
            if let Some(scratch) = sh.search_scratch.as_mut() {
                scratch.clear_caches();
            }
            // A walk that was still inside its post-walk compact when stop was
            // sampled finishes that compact during the join above. Zig samples
            // `walk_active` before the join too (`engine.zig:377`), but its
            // compact has already returned by the time any caller reaches
            // destroy, so the sample is false. A settled walk published its
            // generation; compacting again is the extra relaunch generation
            // (gen 3 vs 2). An unsettled walk was stopped first and still needs
            // the shutdown compact.
            let still_incomplete = self.walk_active.load(Ordering::Acquire) != 0
                || !sh.rescan_queue.is_empty()
                || self.reindex_requested.load(Ordering::Acquire);
            let settled = self.walk_settled.load(Ordering::Acquire);
            if incomplete_at_stop && !settled {
                sh.fsevents_table.clear();
            }
            sh.delta.ops_since_compact() > 0 || still_incomplete || (incomplete_at_stop && !settled)
        };
        if !shared_poisoned
            && !self.shared.is_poisoned()
            && self.persist
            && !self.read_only
            && dirty
            && let Err(err) = self.compact_now()
        {
            crate::log_err!("compact at shutdown failed: {err}");
        }
        if !shared_poisoned && !self.shared.is_poisoned() {
            crate::volumes::save_if_dirty(self);
        }
        drop(
            self.writer_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take(),
        );
    }

    pub fn prepare_snapshot_roots(&self) -> io::Result<()> {
        let dir = self
            .snapshot_dir()
            .ok_or_else(|| io::Error::from(io::ErrorKind::PermissionDenied))?;
        // M2-104: called only by a persisted writer, which holds `writer.lock`.
        for d in [dir.clone(), dir.join(findit_sys::volumes::DIR_NAME)] {
            match snapshot::remove_stale_tmps(&d, &findit_sys::lock::process_alive) {
                Ok(0) => {}
                Ok(n) => {
                    crate::log_info!("removed {n} temporary file(s) left by an earlier writer")
                }
                Err(err) => crate::log_warn!("stale temporary cleanup failed: {err}"),
            }
        }
        let roots = self.roots();
        snapshot::prepare_roots_scope(&dir, &roots.iter().map(Vec::as_slice).collect::<Vec<_>>())?;
        Ok(())
    }

    /// Blocks until no snapshot write is in progress and keeps further writes
    /// from starting while the guard lives. A writer process exiting on a signal
    /// holds it until exit, so it never leaves a half-written temporary behind.
    pub fn hold_snapshot_writes(&self) -> std::sync::MutexGuard<'_, ()> {
        self.compact_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn load_snapshot(&self) -> Option<bool> {
        let timer = Instant::now();
        let dir = self.snapshot_dir()?;
        let loaded = match if self.read_only {
            findit_sys::mmap::load_read_only(&dir)
        } else {
            findit_sys::mmap::load(&dir)
        } {
            Ok(loaded) => loaded,
            Err(snapshot::SnapshotError::NotFound) => return None,
            Err(snapshot::SnapshotError::CorruptSnapshot) => {
                crate::log_warn!("snapshot corrupt; full walk");
                self.set_error(Err::CorruptSnapshot);
                return None;
            }
            Err(err) => {
                crate::log_err!("snapshot load failed: {err:?}");
                self.set_error(Err::Io);
                return None;
            }
        };
        let view = loaded.view;
        let generation = self.gens.create(view.r#gen, view.clone());
        let mut sh = self.shared.lock().unwrap();
        sh.index.publish_snapshot(view.clone());
        self.gens.publish(generation);
        self.record_count
            .store(sh.index.live_count(), Ordering::Release);
        self.snapshot_gen.store(view.r#gen, Ordering::Release);
        self.snapshot_bytes
            .store(view.bytes as u64, Ordering::Release);
        self.launch_mmap_ns
            .store(timer.elapsed().as_nanos() as u64, Ordering::Release);
        self.set_state(IndexState::Ready);
        self.set_message(&format!(
            "snapshot gen {} mapped ({} entries{}) in {} ms",
            view.r#gen,
            view.count(),
            if loaded.from_backup {
                ", from backup"
            } else {
                ""
            },
            self.launch_mmap_ns.load(Ordering::Acquire) / 1_000_000
        ));
        crate::log_info!("{}", self.message_str());
        if self.config.lock().unwrap().index_tags {
            let Shared { index, tags, .. } = &mut *sh;
            if let Err(err) = tags.load(view.tags(), index) {
                crate::log_warn!("tags: snapshot metadata unavailable: {err:?}");
            }
        }
        sh.repo.load(view.repos());
        let replayable = self.watcher.can_replay_snapshot(&sh.roots, view.fsevents());
        if replayable && !self.read_only {
            sh.fsevents_table.extend_from_slice(view.fsevents());
            if std::fs::write(dir.join(crate::watch::CURSOR_NAME), view.fsevents()).is_err() {
                return Some(false);
            }
        }
        Some(replayable)
    }

    fn roots_from_snapshot(&self) {
        let mut sh = self.shared.lock().unwrap();
        // Called only by the read-only constructor immediately after load:
        // no live/frozen overlays exist. Preserve Zig's record scan rather
        // than trusting the separately serialized root-ID table.
        let roots = sh
            .index
            .snap
            .root_records()
            .map(|record| strip_slash(sh.index.name(&record)).to_vec())
            .collect::<Vec<_>>();
        sh.roots = roots.clone();
        self.config.lock().unwrap().roots = roots;
    }

    pub fn reload_config(&self, opts: Options) -> Result<(), EngineError> {
        if opts.roots.is_empty() {
            return Err(EngineError::InvalidArg);
        }
        let result = (|| {
            let config = config_from(&opts);
            let mut extra = extra_from(&opts)?;
            if !extra.ignore.is_empty() {
                self.global_ignore_possible.store(true, Ordering::Release);
            }
            let mut sh = self.shared.lock().unwrap();
            if sh.roots != config.roots && !sh.roots.is_empty() && self.persist && !self.read_only {
                let dir = self.snapshot_dir().ok_or(EngineError::AccessDenied)?;
                match std::fs::remove_file(dir.join("roots.scope")) {
                    Ok(()) => {}
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(_) => return Err(EngineError::Io),
                }
            }
            sh.roots = config.roots.clone();
            *self.config.lock().unwrap() = config;
            if let Some(path) = &opts.ignore_file {
                *self.ignore_file.lock().unwrap() = Some(path.clone());
            }
            self.index_entire_disk
                .store(opts.index_entire_disk, Ordering::Release);
            self.content_enabled
                .store(opts.index_content, Ordering::Release);
            self.semantic_enabled
                .store(opts.index_semantic && opts.index_content, Ordering::Release);
            self.content_max_bytes
                .store(opts.content_max_bytes, Ordering::Release);
            extra.scope = sh.extra.scope.take();
            sh.extra = extra;
            for id in 1..=sh.index.count() {
                let Some(r) = sh.index.get(id) else { continue };
                if r.parent_id != 0 {
                    continue;
                }
                let name = strip_slash(sh.index.name(&r));
                if !sh.roots.iter().any(|root| strip_slash(root) == name) {
                    sh.index.tombstone(id);
                    sh.delta.stats.tombstones += 1;
                    sh.delta.touch();
                }
            }
            sh.volumes.keep = opts.keep_offline_volumes;
            crate::volumes::prune_roots(self, &mut sh);
            sh.rescan_queue.push(Rescan::default());
            Ok(())
        })();
        self.set_semantic_enabled(opts.index_semantic && opts.index_content);
        self.set_content_enabled(opts.index_content);
        result
    }

    pub fn reindex(&self) {
        self.set_state(IndexState::Refreshing);
        self.set_message("reindex requested");
        self.reindex_requested.store(true, Ordering::Release);
    }

    pub fn set_fsevents_table(&self, bytes: &[u8]) {
        let mut sh = self.shared.lock().unwrap();
        sh.fsevents_table.clear();
        sh.fsevents_table.extend_from_slice(bytes);
    }

    /// Applies one coalesced FSEvents batch (`delta.zig:applyFsEvents`).
    pub fn apply_live(&self, events: &[findit_core::delta::FsEvent]) {
        self.apply_live_with(events, false);
    }

    /// [`Engine::apply_live`]; `mute_history` applies synthetic re-check
    /// events whose history the original live events already recorded.
    ///
    /// rfrust M3: `history_muted` is only ever written while the overlap lock
    /// is held, and every history hook runs inside this function under that
    /// lock, so the mute is scoped to exactly one batch: a real FSEvents batch
    /// applied between two re-check chunks records its history.
    pub(crate) fn apply_live_with(
        &self,
        events: &[findit_core::delta::FsEvent],
        mute_history: bool,
    ) {
        self.live_active.fetch_add(1, Ordering::AcqRel);
        struct Applying<'a>(&'a AtomicU32);
        impl Drop for Applying<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::AcqRel);
            }
        }
        let _applying = Applying(&self.live_active);
        // L-09: held through the apply so no walk begins or ends in between.
        let mut overlap = self.overlap.lock().unwrap();
        struct Unmute<'a>(&'a AtomicBool);
        impl Drop for Unmute<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        self.history_muted.store(mute_history, Ordering::Release);
        let _unmute = Unmute(&self.history_muted);
        crate::overlap::note(&mut overlap, events);
        let resolved = crate::live::resolve_events(self, events);
        let sh = self.shared.lock().unwrap();
        let sh = crate::live::apply_fs_events(self, sh, events, &resolved);
        let fixes = crate::live::rename_mismatches(&sh, events, &resolved);
        drop(sh);
        if !fixes.is_empty() {
            // Re-resolve each disagreeing rename path from the filesystem
            // (stat-validated, idempotent); its history is already recorded.
            let synthetic: Vec<findit_core::delta::FsEvent> = fixes
                .iter()
                .map(|(p, on_disk, is_dir)| findit_core::delta::FsEvent {
                    root_id: 0,
                    op: if *on_disk {
                        findit_core::delta::FsEventOp::Created
                    } else {
                        findit_core::delta::FsEventOp::Removed
                    },
                    path: p,
                    event_id: 0,
                    inode: 0,
                    volume_id: 0,
                    is_dir: *is_dir,
                    refresh_source: false,
                })
                .collect();
            crate::log_debug!("live: re-checked {} rename path(s)", synthetic.len());
            self.history_muted.store(true, Ordering::Release);
            let resolved = crate::live::resolve_events(self, &synthetic);
            let sh = self.shared.lock().unwrap();
            drop(crate::live::apply_fs_events(
                self, sh, &synthetic, &resolved,
            ));
            self.history_muted.store(mute_history, Ordering::Release);
            self.rename_rechecks
                .fetch_add(synthetic.len() as u64, Ordering::AcqRel);
        }
        drop(_unmute);
        drop(overlap);
    }

    pub fn set_cursor(&self, root_id: u32, dev: i32, last_id: u64) {
        let mut sh = self.shared.lock().unwrap();
        let mut cursors = self.cursors.lock().unwrap();
        let cursor = crate::watch::Cursor {
            root_id,
            dev,
            last_id,
        };
        if let Some(old) = cursors.iter_mut().find(|c| c.root_id == root_id) {
            *old = cursor;
        } else {
            cursors.push(cursor);
        }
        sh.fsevents_table.clear();
        for cursor in cursors.iter() {
            if cursor.last_id == 0 {
                continue;
            }
            let Some(root) = sh.roots.get(cursor.root_id as usize).cloned() else {
                continue;
            };
            sh.fsevents_table
                .extend_from_slice(format!("{} {} ", cursor.dev, cursor.last_id).as_bytes());
            sh.fsevents_table.extend_from_slice(&root);
            sh.fsevents_table.push(b'\n');
        }
    }

    pub fn on_walk_done(&self, job: &Job) {
        if job.mode == crate::walk::Mode::Full {
            crate::volumes::import_missing(self);
            if self.persist
                && let Err(err) = self.compact_now()
            {
                crate::log_err!("compact after walk failed: {err}");
            }
        } else {
            self.shared.lock().unwrap().delta.last_op_ms = findit_core::delta::now_ms();
        }
        if let Some(content) = &self.shared.lock().unwrap().content {
            content.request_scan();
        }
        self.walk_settled.store(true, Ordering::Release);
    }

    pub fn request_compact(&self) {
        self.compact_requested.store(true, Ordering::Release);
    }

    pub fn enqueue_full_rescan(sh: &mut Shared) {
        if sh.rescan_queue.iter().any(|entry| entry.path.is_none()) {
            return;
        }
        sh.rescan_queue.clear();
        sh.rescan_queue.push(Rescan::default());
    }

    pub fn enqueue_rescan(&self, sh: &mut Shared, path: &[u8]) {
        self.enqueue_rescan_with_fresh(sh, path, false);
    }

    pub(crate) fn enqueue_rescan_with_fresh(&self, sh: &mut Shared, path: &[u8], mut fresh: bool) {
        let want = strip_slash(path);
        // A covering entry wins. It stays fresh only if this request is fresh
        // too: a non-fresh request needs the sweep that Populate skips.
        let mut covered = false;
        for entry in &mut sh.rescan_queue {
            if entry.path.as_ref().is_none_or(|p| {
                let p = strip_slash(p);
                p == want || path_covers(p, want)
            }) {
                entry.fresh &= fresh;
                covered = true;
            }
        }
        if covered {
            return;
        }
        sh.rescan_queue.retain(|entry| {
            if entry
                .path
                .as_ref()
                .is_some_and(|p| path_covers(want, strip_slash(p)))
            {
                fresh &= entry.fresh;
                false
            } else {
                true
            }
        });
        sh.rescan_queue.push(Rescan {
            path: Some(want.to_vec()),
            fresh,
        });
    }

    pub fn pop_rescan(&self) -> Option<Rescan> {
        let mut sh = self.shared.lock().unwrap();
        if sh.rescan_queue.is_empty() {
            return None;
        }
        self.walk_active.fetch_add(1, Ordering::AcqRel);
        Some(sh.rescan_queue.remove(0))
    }

    pub(crate) fn refresh_recents_on_tick(&self) {
        use findit_core::index::{Index, Kind};
        let mut sh = self.shared.lock().unwrap();
        if !sh.index.recents_dirty {
            return;
        }
        let revision = sh.index.recents_revision();
        let total = sh.index.count();
        let mut rebuilt = Index::new();
        let mut next = 1u32;
        while next <= total {
            let end = next.saturating_add(4095).min(total);
            for id in next..=end {
                if let Some(record) = sh.index.get(id)
                    && matches!(record.kind, Kind::File | Kind::Package)
                {
                    rebuilt.push_recent(id, record.mtime_ns);
                }
            }
            if end == total {
                break;
            }
            // Only owned ids/mtime values survive this boundary. Readers keep
            // seeing the previous list. A writer invalidates the whole build.
            sh = self.yield_to_search(sh);
            if self.stopping() || sh.index.recents_revision() != revision {
                return;
            }
            next = end + 1;
        }
        sh.index
            .install_recents_if_unchanged(revision, &mut rebuilt);
    }

    fn maintain(self: Arc<Self>) {
        let mut last_perf_trace = Instant::now();
        let mut last_frecency_checkpoint = Instant::now();
        while !self.stopping() {
            std::thread::sleep(Duration::from_millis(MAINT_TICK_MS));
            if self.stopping() {
                break;
            }
            self.refresh_recents_on_tick();
            self.history.compact_log_if_due();
            if last_frecency_checkpoint.elapsed() >= Duration::from_secs(5) {
                last_frecency_checkpoint = Instant::now();
                if let Some(store) = &self.shared.lock().unwrap().frecency
                    && let Err(error) = store.checkpoint_idle()
                {
                    crate::log_warn!("frecency: idle checkpoint failed: {error:?}");
                }
            }
            if self.perf_trace && last_perf_trace.elapsed() >= Duration::from_secs(5) {
                last_perf_trace = Instant::now();
                if let Some(perf) = self.take_perf_trace() {
                    crate::log_info!(
                        "perf search_count={} lock_wait_ns_sum={} lock_wait_ns_max={} recents_refreshes={}",
                        perf.search_count,
                        perf.search_lock_wait_ns_sum,
                        perf.search_lock_wait_ns_max,
                        perf.search_recents_refreshes
                    );
                }
            }
            if self.reindex_requested.swap(false, Ordering::AcqRel) {
                self.walk_active.fetch_add(1, Ordering::AcqRel);
                {
                    let _walk = self.walk_lock.lock().unwrap();
                    self.watcher.flush_sync(1500);
                    {
                        let mut sh = self.shared.lock().unwrap();
                        sh.index.clear();
                        sh.tags = tags::Table::new();
                        sh.repo.clear();
                    }
                    crate::walk::run_job(&self, &Job::default());
                }
                self.walk_active.fetch_sub(1, Ordering::AcqRel);
                continue;
            }
            for _ in 0..8 {
                let Some(rescan) = self.pop_rescan() else {
                    break;
                };
                if self.stopping() {
                    self.walk_active.fetch_sub(1, Ordering::AcqRel);
                    break;
                }
                {
                    let _walk = self.walk_lock.lock().unwrap();
                    crate::walk::run_job(&self, &rescan.into_job());
                }
                self.walk_active.fetch_sub(1, Ordering::AcqRel);
            }
            crate::volumes::poll(&self);
            self.rebuild_content_if_damaged();
            let due = self
                .shared
                .lock()
                .unwrap()
                .delta
                .compact_due(findit_core::delta::now_ms());
            if (due || self.compact_requested.load(Ordering::Acquire))
                && self.get_state() == IndexState::Ready
                && let Err(err) = self.compact_now()
            {
                crate::log_err!("compact failed: {err}");
            }
        }
    }

    pub fn fill_status(&self, out: &mut Status) {
        let sh = self.shared.lock().unwrap();
        *out = Status {
            state: self.get_state(),
            last_error: Err::from_u32(self.last_error.load(Ordering::Acquire)),
            snapshot_gen: self.snapshot_gen.load(Ordering::Acquire),
            file_count: self.record_count.load(Ordering::Acquire),
            pending_live_ops: (sh.rescan_queue.len().min(u32::MAX as usize) as u32)
                .saturating_add(self.live_active.load(Ordering::Acquire))
                .saturating_add(u32::from(sh.index.recents_dirty)),
            pinned_generations: self.gens.pinned_count(),
            snapshot_bytes: self.snapshot_bytes.load(Ordering::Acquire),
            walk_files_seen: self.files_seen.load(Ordering::Acquire),
            walk_files_indexed: self.files_indexed.load(Ordering::Acquire),
            message: *self.message.lock().unwrap(),
            delta_ops: sh.delta.stats.ops_since_compact,
            history_count: self.history.count(),
            last_fsevent_ms: self
                .last_fsevent_ms
                .load(Ordering::Acquire)
                .max(self.watcher.last_event_ms()),
            compact_count: self.compact_count.load(Ordering::Acquire),
            launch_mmap_ns: self.launch_mmap_ns.load(Ordering::Acquire),
            content_health: self.content_health(&sh),
            content_files: sh.content.as_ref().map_or(0, |c| c.files()),
            content_pending: sh
                .content
                .as_ref()
                .map_or(0, |c| c.pending().max(u32::from(!c.is_idle()))),
            volumes_offline: crate::volumes::offline_count(&sh),
            repo_count: sh.repo.count(),
        };
    }

    pub fn status(&self) -> Status {
        let mut out = Status::default();
        self.fill_status(&mut out);
        out
    }

    pub fn wait_ready(&self) {
        while !self.is_done() {
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    pub fn is_idle(&self) -> bool {
        let sh = self.shared.lock().unwrap();
        sh.rescan_queue.is_empty()
            && !sh.index.recents_dirty
            && !self.reindex_requested.load(Ordering::Acquire)
            && self.walk_active.load(Ordering::Acquire) == 0
            && self.live_active.load(Ordering::Acquire) == 0
            && self.is_done()
            && !self.content_rebuilding.load(Ordering::Acquire)
            && sh.content.as_ref().is_none_or(|c| c.is_idle())
    }

    pub fn wait_idle(&self) {
        self.wait_ready();
        while !self.is_idle() {
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Called only between self-contained writer units, with no borrowed
    /// records carried across. A quiet gate is one atomic load. Before giving
    /// readers access, finish deferred directory deletion propagation so no
    /// child can remain visible beneath a deleted parent.
    pub(crate) fn yield_to_search<'a>(
        &'a self,
        mut guard: MutexGuard<'a, Shared>,
    ) -> MutexGuard<'a, Shared> {
        if self.search_waiting.load(Ordering::Acquire) == 0 {
            return guard;
        }
        guard.index.flush_tombstones();
        self.record_count
            .store(guard.index.live_count(), Ordering::Release);
        drop(guard);
        let start = Instant::now();
        while self.search_waiting.load(Ordering::Acquire) != 0
            && start.elapsed() < Duration::from_millis(20)
        {
            std::thread::yield_now();
            std::thread::sleep(Duration::from_micros(50));
        }
        self.shared.lock().unwrap()
    }

    /// Cancel only the ID's domain. MAX is reserved for uncancellable callers.
    pub fn cancel(&self, query_id: u64) {
        let cutoff = if query_id < (1 << 62) {
            &self.cancel_before
        } else {
            &self.cancel_adhoc_before
        };
        cutoff.fetch_max(query_id.saturating_add(1), Ordering::AcqRel);
    }

    pub fn query(&self, raw: &[u8]) -> crate::search::SearchResult {
        self.query_with_id(raw, u64::MAX)
            .expect("MAX queries cannot be canceled")
    }

    pub fn query_with_id(
        &self,
        raw: &[u8],
        query_id: u64,
    ) -> Result<crate::search::SearchResult, Canceled> {
        let cutoff = if query_id < (1 << 62) {
            &self.cancel_before
        } else {
            &self.cancel_adhoc_before
        };
        self.query_inner(
            raw,
            crate::search::Cancellation::for_engine_query(cutoff, query_id),
            None,
        )
    }

    /// M2-090: one live-service client request. `token` cancels only this
    /// request (any nonzero value), independent of the app's monotonic query
    /// IDs; `overrides` replace the UI scope and result cap for this search.
    pub fn query_for_client(
        &self,
        raw: &[u8],
        overrides: &RequestOverrides,
        token: &AtomicU64,
    ) -> Result<crate::search::SearchResult, Canceled> {
        self.query_inner(
            raw,
            crate::search::Cancellation::new(token, 0),
            Some(overrides),
        )
    }

    fn query_inner(
        &self,
        raw: &[u8],
        cancel: crate::search::Cancellation<'_>,
        overrides: Option<&RequestOverrides>,
    ) -> Result<crate::search::SearchResult, Canceled> {
        self.search_waiting.fetch_add(1, Ordering::AcqRel);
        struct Waiting<'a>(&'a AtomicU32);
        impl Drop for Waiting<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::AcqRel);
            }
        }
        let waiting = Waiting(&self.search_waiting);
        // Reader refresh can also acquire shared. Announce before that work,
        // and remain announced until the actual search lock is acquired.
        self.refresh_body_readers();
        let pinned = self.gens.pin();
        struct Pin<'a>(&'a GenTable, Option<Arc<findit_core::r#gen::Generation>>);
        impl Drop for Pin<'_> {
            fn drop(&mut self) {
                if let Some(g) = &self.1 {
                    self.0.unpin(g);
                }
            }
        }
        let _pin = Pin(&self.gens, pinned);
        let wait_start = Instant::now();
        let mut sh = self.shared.lock().unwrap();
        drop(waiting);
        let wait_ns = wait_start.elapsed().as_nanos().min(u64::MAX as u128) as u64;
        self.search_lock_wait_ns_max
            .fetch_max(wait_ns, Ordering::Relaxed);
        self.search_lock_wait_ns_sum
            .fetch_add(wait_ns, Ordering::Relaxed);
        self.search_count.fetch_add(1, Ordering::Relaxed);
        if self.perf_trace {
            self.perf_trace_max.fetch_max(wait_ns, Ordering::Relaxed);
        }
        // Record the wait even for canceled calls, so performance counters do
        // not hide slow acquisitions when newer keystrokes supersede them.
        if cancel.is_canceled() {
            return Err(Canceled);
        }
        // Zig resets its posting-list arena here. Rust lists own their buffers;
        // insertion scratch must not be cleared by a concurrent query.
        // Overrides live only while this search holds `shared`; nothing else
        // can observe the swapped scope.
        let saved_scope = overrides.map(|o| {
            sh.extra.request_scopes = o.scopes.clone();
            sh.extra.request_max_results = o.max_results;
            sh.extra.scope.take()
        });
        let mut result = crate::search::run(self, &mut sh, raw, cancel);
        if let Some(scope) = saved_scope {
            sh.extra.scope = scope;
            sh.extra.request_scopes = None;
            sh.extra.request_max_results = None;
        }
        result.snapshot_gen = self.snapshot_gen.load(Ordering::Acquire);
        if cancel.is_canceled() {
            Err(Canceled)
        } else {
            Ok(result)
        }
    }

    pub fn file_info(&self, id: u32) -> Option<FileInfo> {
        let sh = self.shared.lock().unwrap();
        let r = sh.index.get(id)?;
        let mut buf = [0; 4096];
        let path = sh.index.write_path(id, &mut buf).ok()?.to_vec();
        Some(FileInfo {
            id,
            kind: r.kind,
            flags: u32::from(r.flags) | crate::volumes::offline_flag(&sh, id),
            size: r.size,
            mtime_ns: r.mtime_ns,
            inode: r.inode,
            path,
        })
    }

    pub fn record_open(&self, path: &[u8]) -> Result<(), EngineError> {
        if path.is_empty() {
            return Err(EngineError::InvalidArg);
        }
        let mut sh = self.shared.lock().unwrap();
        let id = sh.index.lookup_path(path).unwrap_or(0);
        let mtime = sh.index.get(id).map_or(0, |r| r.mtime_ns / 1_000_000);
        if let Some(store) = &mut sh.frecency {
            store
                .record_open(path, id, mtime)
                .map_err(|_| EngineError::Io)?;
            self.sync_opened(&mut sh);
            return Ok(());
        }
        if let Some(i) = sh.opened.iter().position(|o| o.path == path) {
            let mut opened = sh.opened.remove(i);
            if opened.id == 0 {
                opened.id = id;
            }
            sh.opened.insert(0, opened);
        } else {
            sh.opened.insert(
                0,
                Opened {
                    path: path.to_vec(),
                    id,
                },
            );
            sh.opened.truncate(OPENED_CAP);
        }
        Ok(())
    }

    pub fn resolve_opened(&self, sh: &mut Shared) {
        if let Some(store) = &mut sh.frecency {
            let count = self.record_count.load(Ordering::Acquire);
            let full = store.generation != sh.opened_gen
                || frecency::now_ms() - sh.opened_sync_ms > 60_000;
            if full || count != sh.opened_count {
                // Keep the original clock update: scores/order can change with age.
                store.tick();
                if full {
                    self.sync_opened(sh);
                } else {
                    let ranked = store.ranked_prefix(OPENED_CAP * 4);
                    self.install_opened(sh, ranked);
                }
            }
        } else {
            for opened in &mut sh.opened {
                if opened.id == 0 {
                    opened.id = sh.index.lookup_path(&opened.path).unwrap_or(0);
                }
            }
        }
    }

    pub fn sync_opened(&self, sh: &mut Shared) {
        let Some(store) = &sh.frecency else {
            return;
        };
        #[cfg(test)]
        {
            sh.opened_full_syncs += 1;
        }
        let ranked = store.ranked();
        self.install_opened(sh, ranked);
    }

    fn install_opened(&self, sh: &mut Shared, ranked: Vec<frecency::Ranked>) {
        let Some(store) = &mut sh.frecency else {
            return;
        };
        let mut fresh = Vec::with_capacity(OPENED_CAP);
        for mut ranked in ranked.into_iter().take(OPENED_CAP * 4) {
            if fresh.len() >= OPENED_CAP {
                break;
            }
            #[cfg(test)]
            {
                sh.opened_resolve_visits += 1;
            }
            frecency::Store::resolve(&sh.index, &mut ranked.row);
            if let Some(row) = store.rows.get_mut(&frecency::path_hash(&ranked.row.path)) {
                row.id = ranked.row.id;
            }
            if ranked.row.id != 0 {
                fresh.push(Opened {
                    path: ranked.row.path,
                    id: ranked.row.id,
                });
            }
        }
        sh.opened = fresh;
        sh.opened_gen = store.generation;
        sh.opened_count = self.record_count.load(Ordering::Acquire);
        // Preserve the original clock's refresh epoch, including count refreshes.
        sh.opened_sync_ms = frecency::now_ms();
    }

    pub fn history_hook(&self, kind: findit_core::history::Kind, from: &[u8], to: &[u8]) {
        // Zig history::record routes through watcherFor; a stopped watcher has
        // no lineage store, including when applying an explicitly injected batch.
        if self.watcher.is_watching() && !self.history_muted.load(Ordering::Acquire) {
            self.history.record(kind, from, to);
        }
    }
    pub fn set_context(&self, path: Option<&[u8]>) {
        self.shared.lock().unwrap().repo.set_context(path);
    }
    pub fn history_json(&self, file_id: u32) -> Option<String> {
        let info = self.file_info(file_id)?;
        Some(self.history.lineage_json(&info.path))
    }
    pub fn history_lookup(&self, old_path: &[u8]) -> Option<Vec<u8>> {
        self.history
            .resolve(old_path)
            .filter(|r| !r.deleted)
            .map(|r| r.path)
    }
    pub fn repo_info_json(&self, repo_id: u32) -> Option<String> {
        let mut sh = self.shared.lock().unwrap();
        let Shared { index, repo, .. } = &mut *sh;
        repo.info_json(index, repo_id)
    }
    pub fn volumes_json(&self) -> String {
        crate::volumes::to_json(self)
    }
    pub fn forget_volume(&self, volume_id: u32) -> Result<(), crate::volumes::NotFound> {
        crate::volumes::forget(self, volume_id)
    }
}

impl Engine {
    pub fn semantic_stats(&self) -> (u32, u64) {
        let vectors = self
            .shared
            .lock()
            .unwrap()
            .semantic
            .as_ref()
            .map_or(0, |s| s.vector_count());
        let mut bytes = 0;
        if let Some(dir) = self.app_support_dir.as_deref().map(byte_path) {
            for suffix in ["", "-wal", "-shm"] {
                let path = dir
                    .join("index")
                    .join(format!("{}{suffix}", semantic::DB_NAME));
                if path.as_os_str().as_bytes().len() >= 4096 {
                    continue;
                }
                if let Ok(meta) = std::fs::metadata(path) {
                    bytes += meta.len();
                }
            }
        }
        (vectors, bytes)
    }

    pub fn content_snippets_json(&self, file_id: u32, raw_query: &[u8]) -> Result<String, Err> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos().min(i64::MAX as u128) as i64);
        let mut query = findit_core::query::Query::default();
        query.parse(raw_query, now, &mut || 0);
        let has_content = query
            .filter_list()
            .iter()
            .any(|f| !f.neg && matches!(f.kind, findit_core::query::FilterKind::Content(_)));
        if !has_content && query.positive_iter().is_empty() {
            return Ok("[]".into());
        }
        let max_bytes = self
            .shared
            .lock()
            .unwrap()
            .content
            .as_ref()
            .map_or(findit_store::content::DEFAULT_MAX_BYTES, |c| c.max_bytes);
        let info = self.file_info(file_id).ok_or(Err::NotFound)?;
        if info.kind != findit_core::index::Kind::File {
            return Err(Err::NotFound);
        }
        let path = byte_path(&info.path);
        if findit_store::content::is_extracted_name(&info.path) {
            // M2-044: host-extracted documents answer from the stored,
            // stamp-checked text and anchors; a stale or never-extracted body
            // stays empty rather than showing an old passage.
            let content = self.shared.lock().unwrap().content.clone();
            let Some(content) = content else {
                return Ok("[]".into());
            };
            let meta = std::fs::metadata(path).map_err(|_| Err::NotFound)?;
            if !meta.is_file() {
                return Err(Err::NotFound);
            }
            use std::os::unix::fs::MetadataExt;
            let current = findit_store::content::KnownMeta {
                mtime_ns: meta.mtime() * 1_000_000_000 + meta.mtime_nsec(),
                size: meta.len(),
            };
            return content
                .store()
                .extracted_snippets_json(&info.path, current, raw_query, now)
                .map_err(|_| Err::Io);
        }
        let _ = path;
        // rfrust item 5: read through a descriptor opened without following
        // a symlink and verified to be the indexed regular file.
        let (file, _) = open_indexed_regular(&info.path, info.inode)?;
        findit_store::content::snippets_json_for_file(file, raw_query, max_bytes, now).map_err(
            |err| match err {
                findit_store::content::ContentError::NotFound => Err::NotFound,
                _ => Err::Io,
            },
        )
    }
}

/// M2-091: bounded text of one indexed file for agent preview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewText {
    pub text: String,
    pub truncated: bool,
    /// `extracted` (stored host-extracted document text) or `file` (plain text).
    pub origin: &'static str,
}

/// Upper bound on one preview, whatever the caller asks for.
pub const PREVIEW_MAX_BYTES: usize = 256 * 1024;

impl Engine {
    /// M2-091: the text Findit would preview for an indexed regular file, at
    /// most `max_bytes` (clamped to [`PREVIEW_MAX_BYTES`]) of valid UTF-8 with
    /// secrets redacted. Secret-named files (`content::is_secret_name`) are
    /// refused (`Unsupported`); unindexed paths are `NotFound`. Extracted
    /// documents answer only from stamp-matching stored text.
    pub fn preview_text(&self, path: &[u8], max_bytes: usize) -> Result<PreviewText, Err> {
        use findit_store::content;
        use std::io::Read;
        let max_bytes = max_bytes.clamp(1, PREVIEW_MAX_BYTES);
        if content::is_secret_name(path) {
            return Err(Err::Unsupported);
        }
        let id = self
            .shared
            .lock()
            .unwrap()
            .index
            .lookup_path(path)
            .ok_or(Err::NotFound)?;
        let info = self.file_info(id).ok_or(Err::NotFound)?;
        if info.kind != findit_core::index::Kind::File {
            return Err(Err::NotFound);
        }
        // rfrust item 5: one descriptor, opened with O_NOFOLLOW and checked
        // (fstat: regular file, the index entry's inode), serves both the
        // stamp and the read; a swap to a symlink or another file after the
        // index lookup is refused instead of followed.
        let (mut file, meta) = open_indexed_regular(path, info.inode)?;
        let (mut bytes, origin) = if content::is_extracted_name(path) {
            let store = self
                .shared
                .lock()
                .unwrap()
                .content
                .clone()
                .ok_or(Err::NotFound)?;
            use std::os::unix::fs::MetadataExt;
            let current = content::KnownMeta {
                mtime_ns: meta.mtime() * 1_000_000_000 + meta.mtime_nsec(),
                size: meta.len(),
            };
            let (_, text) = store
                .store()
                .extracted_text(path, current)
                .map_err(|_| Err::Io)?
                .ok_or(Err::NotFound)?;
            (text, "extracted")
        } else if content::is_text_candidate(path_basename(path)) {
            let mut bytes = Vec::new();
            // rfrust L1: read past the limit so a secret cut by it is still
            // recognised and blanked whole.
            file.by_ref()
                .take((max_bytes + content::REDACT_LOOKAHEAD) as u64)
                .read_to_end(&mut bytes)
                .map_err(|_| Err::Io)?;
            if content::looks_binary(&bytes) {
                return Err(Err::Unsupported);
            }
            (bytes, "file")
        } else {
            return Err(Err::Unsupported);
        };
        let truncated = bytes.len() > max_bytes;
        // Trim only an incomplete trailing scalar at the byte limit.
        let valid = match std::str::from_utf8(&bytes[..bytes.len().min(max_bytes)]) {
            Ok(kept) => kept.len(),
            Err(e) if e.error_len().is_none() && truncated => e.valid_up_to(),
            Err(_) => return Err(Err::Unsupported),
        };
        // Redact the whole window, then cut (rfrust L1).
        content::redact_secrets(&mut bytes);
        bytes.truncate(valid);
        // Redaction writes ASCII spaces; a fallback 8 KiB key blank could split
        // a scalar, so convert lossily rather than refusing.
        let text = String::from_utf8_lossy(&bytes).into_owned();
        Ok(PreviewText {
            text,
            truncated,
            origin,
        })
    }
}

fn path_basename(path: &[u8]) -> &[u8] {
    path.rsplit(|&b| b == b'/').next().unwrap_or(path)
}

/// rfrust item 5: opens an indexed file for reading its bytes without a
/// check-then-open race. `O_NOFOLLOW` refuses a last component that is (or
/// was swapped for) a symlink; `fstat` on the descriptor requires a regular
/// file and, when the index knows it, the indexed inode, so a parent folder
/// swapped for a symlink to another tree, or a file replaced by another one,
/// is refused too (`NotFound`, as for a stale entry). `O_NONBLOCK` keeps a
/// FIFO swapped in from blocking the open. Evicted (dataless) files are
/// `Unsupported` and are not opened. Paths over `PATH_MAX` open relatively.
pub(crate) fn open_indexed_regular(
    path: &[u8],
    inode: u64,
) -> Result<(std::fs::File, std::fs::Metadata), Err> {
    use rustix::fs::{CWD, Mode, OFlags, openat};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    #[cfg(target_os = "macos")]
    let dataless = |meta: &std::fs::Metadata| {
        use std::os::macos::fs::MetadataExt;
        meta.st_flags() & crate::walk::SF_DATALESS != 0
    };
    #[cfg(not(target_os = "macos"))]
    let dataless = |_: &std::fs::Metadata| false;
    // Do not open (and so materialize) an evicted file; checked again below.
    if path.len() < crate::walk::OPEN_CHUNK
        && let Ok(meta) = std::fs::symlink_metadata(byte_path(path))
        && dataless(&meta)
    {
        return Err(Err::Unsupported);
    }
    let flags =
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOCTTY;
    let fd = if path.len() < crate::walk::OPEN_CHUNK {
        openat(CWD, std::ffi::OsStr::from_bytes(path), flags, Mode::empty())
    } else {
        let cut = path.iter().rposition(|&b| b == b'/').ok_or(Err::NotFound)?;
        let dir = crate::walk::open_dir(if cut == 0 { &path[..1] } else { &path[..cut] })
            .map_err(|_| Err::NotFound)?;
        openat(
            &dir,
            std::ffi::OsStr::from_bytes(&path[cut + 1..]),
            flags,
            Mode::empty(),
        )
    }
    .map_err(|_| Err::NotFound)?;
    let file = std::fs::File::from(fd);
    let meta = file.metadata().map_err(|_| Err::NotFound)?;
    if !meta.is_file() || (inode != 0 && meta.ino() != inode) {
        return Err(Err::NotFound);
    }
    if dataless(&meta) {
        return Err(Err::Unsupported);
    }
    Ok((file, meta))
}

fn path_covers(ancestor: &[u8], descendant: &[u8]) -> bool {
    if ancestor.is_empty() {
        return false;
    }
    if ancestor == b"/" {
        return descendant.len() > 1 && descendant[0] == b'/';
    }
    descendant.len() > ancestor.len()
        && descendant.starts_with(ancestor)
        && descendant[ancestor.len()] == b'/'
}

impl Engine {
    /// delta.zig:537-662. compact_lock serializes owners of frozen-layer readers.
    fn compact_inner(&self) -> std::io::Result<()> {
        use findit_core::snapshot;
        let _compact = self.compact_lock.lock().unwrap();
        let timer = std::time::Instant::now();
        let (generation, tags, repos, fsevents, frozen, ops_frozen, freeze_ms) = {
            let mut sh = self.shared.lock().unwrap();
            let generation = self.gens.current_gen() + 1;
            let tags = sh.tags.serialize(&sh.index);
            let repos = sh.repo.serialize();
            // L-09: a diverged index must reconcile at the next start.
            let fsevents = if self.index_diverged.load(Ordering::Acquire) {
                Vec::new()
            } else {
                sh.fsevents_table.clone()
            };
            sh.index.freeze();
            let frozen = Arc::clone(sh.index.frozen.as_ref().unwrap());
            (
                generation,
                tags,
                repos,
                fsevents,
                frozen,
                sh.delta.stats.ops_since_compact,
                findit_core::delta::now_ms(),
            )
        };
        let freeze_time = timer.elapsed();
        let dir = self.snapshot_dir();
        let persisted = dir.is_some();
        let mut write_us = 0u128;
        let mut map_us = 0u128;
        let mut commit_us = 0u128;
        // M2-104: a per-process name, so a signal or crash mid-write leaves a
        // file the next writer can attribute to a dead owner and remove.
        let tmp_name = snapshot::unique_tmp_name(snapshot::FILE_NAME);
        let serialized = (|| -> std::io::Result<(snapshot::View, u64)> {
            if let Some(dir) = &dir {
                let t = std::time::Instant::now();
                let bytes = snapshot::write_stream(
                    dir, &tmp_name, &frozen, generation, &fsevents, &repos, &tags,
                )
                .map_err(|err| {
                    crate::log_err!("snapshot write failed: {err}");
                    self.set_error(Err::Io);
                    err
                })?;
                write_us = t.elapsed().as_micros();
                let t = std::time::Instant::now();
                let view =
                    findit_sys::mmap::map_file(&dir.join(&tmp_name), false).map_err(|err| {
                        crate::log_err!("snapshot remap failed: {err:?}");
                        std::io::Error::other(format!("snapshot remap failed: {err:?}"))
                    })?;
                map_us = t.elapsed().as_micros();
                let t = std::time::Instant::now();
                snapshot::commit_tmp_named(dir, &tmp_name).map_err(|err| {
                    crate::log_err!("snapshot commit failed: {err}");
                    self.set_error(Err::Io);
                    err
                })?;
                commit_us = t.elapsed().as_micros();
                Ok((view, bytes))
            } else {
                let buf = snapshot::build(&frozen, generation, &fsevents, &repos, &tags);
                let bytes = buf.len() as u64;
                let view = snapshot::parse_bytes(Arc::new(buf), false).map_err(|err| {
                    std::io::Error::other(format!("snapshot parse failed: {err:?}"))
                })?;
                Ok((view, bytes))
            }
        })();
        let (view, bytes) = match serialized {
            Ok(result) => result,
            Err(err) => {
                if let Some(dir) = &dir {
                    let _ = std::fs::remove_file(dir.join(&tmp_name));
                }
                self.rollback_compact(frozen);
                return Err(err);
            }
        };
        let g = self.gens.create(generation, view.clone());
        let serialize_time = timer.elapsed() - freeze_time;
        let mut sh = self.shared.lock().unwrap();
        if !sh
            .index
            .frozen
            .as_ref()
            .is_some_and(|f| Arc::ptr_eq(f, &frozen))
        {
            crate::log_warn!(
                "compact: index cleared during serialisation; gen {generation} discarded"
            );
            return Ok(());
        }
        sh.index.publish_snapshot(view.clone());
        self.gens.publish(g);
        sh.delta.stats.ops_since_compact =
            sh.delta.stats.ops_since_compact.saturating_sub(ops_frozen);
        sh.delta.dirty_since_ms = if sh.delta.stats.ops_since_compact > 0 {
            freeze_ms
        } else {
            0
        };
        self.snapshot_gen.store(generation, Ordering::Release);
        self.snapshot_bytes.store(bytes, Ordering::Release);
        self.compact_count.fetch_add(1, Ordering::Relaxed);
        self.record_count
            .store(sh.index.live_count(), Ordering::Release);
        let fresh_records = sh.index.delta_count();
        drop(sh);
        if std::env::var_os("FINDIT_COMPACT_TRACE").is_some() {
            eprintln!(
                "compact_trace records={} freeze_us={} write_us={write_us} map_us={map_us} commit_us={commit_us} serialise_us={} total_us={}",
                view.count(),
                freeze_time.as_micros(),
                serialize_time.as_micros(),
                timer.elapsed().as_micros()
            );
        }
        crate::log_info!(
            "compact{}: gen {}, {} records, {} bytes, freeze {} us, serialise {} ms, total {} ms, {} records written meanwhile",
            if persisted { "" } else { " (in-memory)" },
            generation,
            view.count(),
            bytes,
            freeze_time.as_micros(),
            serialize_time.as_millis(),
            timer.elapsed().as_millis(),
            fresh_records
        );
        Ok(())
    }

    /// delta.zig:666-678: detached layers die with this Arc; attached layers merge.
    fn rollback_compact(&self, frozen: Arc<Index>) {
        let mut sh = self.shared.lock().unwrap();
        let attached = sh
            .index
            .frozen
            .as_ref()
            .is_some_and(|f| Arc::ptr_eq(f, &frozen));
        drop(frozen);
        if attached {
            sh.index.unfreeze();
        }
    }
}

impl Engine {
    pub fn compact_now(&self) -> io::Result<()> {
        self.compact_requested.store(false, Ordering::Release);
        self.compact_inner()?;
        crate::volumes::export_all(self);
        crate::volumes::save_if_dirty(self);
        Ok(())
    }
}

// engine_test.zig fixture tests.
// Skipped C ABI-only tests: 296-340 and 693-735 (belong to findit-ffi;
// engine cannot depend on its downstream FFI crate). Scope ABI calls 641-648
// are exercised through the equivalent Rust set_scope API below.
// No watcher/live FSEvents tests occur in this Zig file.
#[cfg(test)]
mod fixture_tests {
    use super::*;
    use crate::search::SearchResult;
    use std::ops::Deref;
    use std::os::unix::ffi::OsStrExt;

    #[test]
    fn waiting_search_gets_lock_before_writer_continues() {
        let fixture = Fixture::new(&["quartz.txt"]);
        let engine = fixture.engine(false);
        engine.wait_idle();
        engine.reset_perf();
        let guard = engine.shared.lock().unwrap();
        let searching = engine.0.clone();
        let worker = std::thread::spawn(move || searching.query(b"quartz"));
        let deadline = Instant::now() + Duration::from_secs(2);
        while engine.search_waiting.load(Ordering::Acquire) == 0 && Instant::now() < deadline {
            std::thread::yield_now();
        }
        let waiting = engine.search_waiting.load(Ordering::Acquire);
        let guard = engine.yield_to_search(guard);
        let completed = engine.search_count.load(Ordering::Acquire);
        drop(guard);
        let result = worker.join().unwrap();
        assert_eq!(waiting, 1, "query announces itself before taking shared");
        assert_eq!(completed, 1, "writer steps aside for the queued search");
        assert_eq!(engine.search_waiting.load(Ordering::Acquire), 0);
        assert_eq!(result.items.len(), 1);
    }

    #[test]
    fn writer_search_gate_has_a_bounded_wait() {
        let fixture = Fixture::new(&[]);
        let engine = fixture.engine(false);
        engine.wait_idle();
        let guard = engine.shared.lock().unwrap();
        // A persistent announced waiter models a continuous search stream.
        // The writer must resume rather than waiting for an unreachable zero.
        engine.search_waiting.store(1, Ordering::Release);
        let start = Instant::now();
        let guard = engine.yield_to_search(guard);
        let elapsed = start.elapsed();
        engine.search_waiting.store(0, Ordering::Release);
        drop(guard);
        assert!(elapsed >= Duration::from_millis(20));
        assert!(
            elapsed < Duration::from_secs(1),
            "bounded gate: {elapsed:?}"
        );
    }

    #[test]
    fn yielding_flushes_deferred_directory_descendants_before_search() {
        let fixture = Fixture::new(&["folder/needle.txt"]);
        let engine = fixture.engine(false);
        engine.wait_idle();
        engine.watcher.stop();
        let mut guard = engine.shared.lock().unwrap();
        let parent = guard.index.lookup_path(&fixture.path("folder")).unwrap();
        guard.index.tombstone_deferred(parent);
        let searching = engine.0.clone();
        let worker = std::thread::spawn(move || searching.query(b"needle"));
        let deadline = Instant::now() + Duration::from_secs(2);
        while engine.search_waiting.load(Ordering::Acquire) == 0 && Instant::now() < deadline {
            std::thread::yield_now();
        }
        let guard = engine.yield_to_search(guard);
        drop(guard);
        let result = worker.join().unwrap();
        assert!(
            result.items.is_empty(),
            "no descendants of a deleted directory may escape a yield"
        );
    }

    #[test]
    fn yielding_live_batch_is_not_idle_until_application_finishes() {
        use findit_core::delta::{FsEvent, FsEventOp};
        let fixture = Fixture::new(&["quartz.txt"]);
        let engine = fixture.engine(false);
        engine.wait_idle();
        engine.watcher.stop();
        engine.search_waiting.store(1, Ordering::Release);
        let path = fixture.path("quartz.txt");
        let applying = engine.0.clone();
        let worker = std::thread::spawn(move || {
            let event = FsEvent {
                root_id: 0,
                op: FsEventOp::Modified,
                path: &path,
                event_id: 1,
                inode: 0,
                volume_id: 0,
                is_dir: false,
                refresh_source: false,
            };
            applying.apply_live(&vec![event; 100]);
        });
        let deadline = Instant::now() + Duration::from_secs(1);
        while engine.live_active.load(Ordering::Acquire) == 0 && Instant::now() < deadline {
            std::thread::yield_now();
        }
        let active = engine.live_active.load(Ordering::Acquire);
        let pending = engine.status().pending_live_ops;
        let (tx, rx) = std::sync::mpsc::channel();
        let waiting = engine.0.clone();
        let waiter = std::thread::spawn(move || {
            waiting.wait_idle();
            tx.send(()).unwrap();
        });
        let returned_early = rx.recv_timeout(Duration::from_millis(50)).is_ok();
        engine.search_waiting.store(0, Ordering::Release);
        worker.join().unwrap();
        waiter.join().unwrap();
        assert_eq!(active, 1);
        assert!(!returned_early, "yielded live batch must remain busy");
        assert!(pending > 0, "status must include an active live batch");
        assert_eq!(engine.live_active.load(Ordering::Acquire), 0);
    }

    #[test]
    fn readonly_small_snapshot_is_idle_without_a_priming_query() {
        let fx = Fixture::new(&["recent.txt", "older.txt"]);
        let support = tempfile::tempdir().unwrap();
        let mut opts = fx.options();
        opts.persist = true;
        opts.app_support_dir = Some(support.path().as_os_str().as_bytes().to_vec());
        let writer = fx.configured(opts.clone());
        writer.wait_idle();
        writer.compact_now().unwrap();
        drop(writer);
        opts.read_only = true;
        let reader = fx.configured(opts);
        assert!(
            reader.is_idle(),
            "read-only engines have no maintenance thread to clear dirty recents"
        );
        assert!(!reader.shared.lock().unwrap().index.recents_dirty);
        assert_eq!(reader.search_count.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn dirty_recents_are_not_rebuilt_by_query_and_are_exact_at_idle() {
        use findit_core::index::{Index, Kind};
        let fx = Fixture::new(&[]);
        let e = fx.engine(false);
        e.wait_idle();
        e.watcher.stop();
        e.reset_perf();
        let mut sh = e.shared.lock().unwrap();
        let root = sh.index.lookup_path(&fx.path("")).unwrap();
        for i in 0..5_000 {
            sh.index.add_record(
                root,
                format!("recent-{i}.txt").as_bytes(),
                Kind::File,
                0,
                1,
                i,
            );
        }
        sh.index.refresh_recents();
        let newest: Vec<_> = sh.index.recents.iter().map(|r| r.id).collect();
        for id in newest {
            sh.index.tombstone(id);
        }
        assert!(sh.index.recents_dirty);
        let mut reference = Index::new();
        for id in 1..=sh.index.count() {
            if let Some(r) = sh.index.get(id)
                && matches!(r.kind, Kind::File | Kind::Package)
            {
                reference.push_recent(id, r.mtime_ns);
            }
        }
        let expected: Vec<_> = reference
            .recent_list()
            .iter()
            .map(|r| (r.id, r.mtime_ns))
            .collect();
        e.record_count
            .store(sh.index.live_count(), Ordering::Release);
        crate::search::run(
            &e,
            &mut sh,
            b"",
            crate::search::Cancellation::new(&e.cancel_before, u64::MAX),
        );
        let still_dirty = sh.index.recents_dirty;
        let query_refreshes = e.search_recents_refreshes.load(Ordering::Relaxed);
        drop(sh);
        println!(
            "groundwork_recents query_refreshes={query_refreshes} dirty_after_query={still_dirty}"
        );
        assert_eq!(
            query_refreshes, 0,
            "a query must not scan the full index for recents"
        );
        assert!(still_dirty, "maintenance owns the deferred rebuild");
        e.wait_idle();
        e.query(b"");
        let sh = e.shared.lock().unwrap();
        let actual: Vec<_> = sh
            .index
            .recent_list()
            .iter()
            .map(|r| (r.id, r.mtime_ns))
            .collect();
        assert!(!sh.index.recents_dirty);
        assert_eq!(
            actual, expected,
            "idle queries see the exact original full-scan list"
        );
    }

    #[test]
    fn recents_refresh_counter_trace_windows_and_reset() {
        let fx = Fixture::new(&["quartz.txt"]);
        let e = fx.engine(false);
        e.wait_idle();
        e.watcher.stop();
        e.reset_perf();
        e.search_recents_refreshes.fetch_add(1, Ordering::Relaxed);
        e.query(b"quartz");
        e.query(b"quartz");
        assert_eq!(e.perf().search_recents_refreshes, 1);
        assert_eq!(e.take_perf_trace().unwrap().search_recents_refreshes, 1);
        e.search_recents_refreshes.fetch_add(1, Ordering::Relaxed);
        e.query(b"quartz");
        assert_eq!(e.perf().search_recents_refreshes, 2);
        assert_eq!(e.take_perf_trace().unwrap().search_recents_refreshes, 1);
        e.reset_perf();
        assert_eq!(e.perf().search_recents_refreshes, 0);
    }

    #[test]
    fn perf_counters_track_queries_and_reset() {
        let fixture = Fixture::new(&["quartz.txt"]);
        let engine = fixture.engine(false);
        engine.wait_idle();
        assert_eq!(engine.perf(), PerfCounters::default());
        fixture.matches(&engine, "quartz", &["quartz.txt"], &[]);
        fixture.matches(&engine, "missing", &[], &["quartz.txt"]);
        let perf = engine.perf();
        assert_eq!(perf.search_count, 2);
        assert!(perf.search_lock_wait_ns_sum >= perf.search_lock_wait_ns_max);
        engine.reset_perf();
        assert_eq!(engine.perf(), PerfCounters::default());
        fixture.matches(&engine, "quartz", &["quartz.txt"], &[]);
        assert_eq!(engine.perf().search_count, 1);
    }

    #[test]
    fn perf_trace_windows_do_not_reset_cumulative_counters() {
        let fixture = Fixture::new(&["quartz.txt"]);
        let engine = fixture.engine(false);
        engine.wait_idle();
        assert_eq!(engine.take_perf_trace(), None);
        engine.query(b"quartz");
        let first = engine.take_perf_trace().unwrap();
        assert_eq!(first.search_count, 1);
        assert_eq!(
            first.search_lock_wait_ns_sum,
            engine.perf().search_lock_wait_ns_sum
        );
        assert_eq!(engine.take_perf_trace(), None);
        engine.query(b"quartz");
        let second = engine.take_perf_trace().unwrap();
        assert_eq!(second.search_count, 1);
        assert_eq!(engine.perf().search_count, 2);
        assert_eq!(
            first.search_lock_wait_ns_sum + second.search_lock_wait_ns_sum,
            engine.perf().search_lock_wait_ns_sum
        );
        // Reset can be followed by exactly as many queries as the old window.
        // Comparing cumulative counts alone must not hide that new window.
        engine.reset_perf();
        engine.query(b"quartz");
        engine.query(b"quartz");
        let after_reset = engine.take_perf_trace().unwrap();
        assert_eq!(after_reset.search_count, 2);
        assert_eq!(
            after_reset.search_lock_wait_ns_sum,
            engine.perf().search_lock_wait_ns_sum
        );
        engine.reset_perf();
        assert_eq!(engine.take_perf_trace(), None);
        engine.query(b"quartz");
        assert_eq!(engine.take_perf_trace().unwrap().search_count, 1);
    }
    struct Running(Arc<Engine>);
    impl Deref for Running {
        type Target = Engine;
        fn deref(&self) -> &Engine {
            &self.0
        }
    }
    impl Drop for Running {
        fn drop(&mut self) {
            self.0.destroy();
        }
    }
    #[test]
    fn live_metadata_io_does_not_hold_shared() {
        use findit_core::delta::{FsEvent, FsEventOp};
        let fx = Fixture::new(&["existing.txt"]);
        let e = fx.engine(false);
        e.0.wait_idle();
        e.0.watcher.stop();
        e.0.config.lock().unwrap().index_tags = true;
        fx.write("new/nested/created.txt", b"created");
        let observed = Arc::new(AtomicU32::new(0));
        let blocked = Arc::new(AtomicU32::new(0));
        let weak = Arc::downgrade(&e.0);
        let observations = observed.clone();
        let locked = blocked.clone();
        crate::live::IO_OBSERVER.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                observations.fetch_add(1, Ordering::Relaxed);
                if weak.upgrade().unwrap().shared.try_lock().is_err() {
                    locked.fetch_add(1, Ordering::Relaxed);
                }
            }))
        });
        let p = fx.path("new/nested/created.txt");
        let ev = FsEvent {
            root_id: 0,
            event_id: 1,
            volume_id: 0,
            path: &p,
            op: FsEventOp::Created,
            inode: 0,
            is_dir: false,
            refresh_source: false,
        };
        e.0.apply_live(&[ev]);
        crate::live::IO_OBSERVER.with(|slot| *slot.borrow_mut() = None);
        assert!(observed.load(Ordering::Relaxed) >= 3);
        assert_eq!(
            blocked.load(Ordering::Relaxed),
            0,
            "metadata I/O ran while shared was locked"
        );
        assert!(e.0.shared.lock().unwrap().index.lookup_path(&p).is_some());
    }

    #[test]
    fn stale_missing_live_resolution_preserves_newer_indexed_file() {
        use findit_core::delta::{FsEvent, FsEventOp};
        let fx = Fixture::new(&["changing.txt"]);
        let e = fx.engine(false);
        e.wait_idle();
        e.watcher.stop();
        let path = fx.path("changing.txt");
        std::fs::remove_file(fx.root.join("changing.txt")).unwrap();
        let event = FsEvent {
            root_id: 0,
            event_id: 1,
            volume_id: 0,
            path: &path,
            op: FsEventOp::Modified,
            inode: 0,
            is_dir: false,
            refresh_source: false,
        };
        let resolved = crate::live::resolve_events(&e, std::slice::from_ref(&event));
        // Another writer installs the file's new incarnation in the gap.
        fx.write("changing.txt", b"replacement");
        e.apply_live(std::slice::from_ref(&event));
        let before = e.shared.lock().unwrap().index.lookup_path(&path).unwrap();
        let sh = e.shared.lock().unwrap();
        drop(crate::live::apply_fs_events(
            &e,
            sh,
            std::slice::from_ref(&event),
            &resolved,
        ));
        let sh = e.shared.lock().unwrap();
        let after = sh.index.lookup_path(&path);
        let size = sh.index.get(before).map(|r| r.size);
        drop(sh);
        assert_eq!(after, Some(before));
        assert_eq!(size, Some(11));
        // A current removal remains effective: the guard does not suppress it.
        std::fs::remove_file(fx.root.join("changing.txt")).unwrap();
        e.apply_live(&[FsEvent {
            op: FsEventOp::Removed,
            ..event
        }]);
        assert!(e.shared.lock().unwrap().index.lookup_path(&path).is_none());
    }

    #[test]
    fn stale_live_file_stat_does_not_replace_a_new_directory() {
        use findit_core::delta::{FsEvent, FsEventOp};
        let fx = Fixture::new(&["changing"]);
        let e = fx.engine(false);
        e.wait_idle();
        e.watcher.stop();
        let path = fx.path("changing");
        let event = FsEvent {
            root_id: 0,
            event_id: 1,
            volume_id: 0,
            path: &path,
            op: FsEventOp::Modified,
            inode: 0,
            is_dir: false,
            refresh_source: false,
        };
        let resolved = crate::live::resolve_events(&e, std::slice::from_ref(&event));
        std::fs::remove_file(fx.root.join("changing")).unwrap();
        fx.write("changing/child.txt", b"replacement");
        e.apply_live(&[FsEvent {
            is_dir: true,
            ..event.clone()
        }]);
        e.wait_idle();
        let sh = e.shared.lock().unwrap();
        drop(crate::live::apply_fs_events(
            &e,
            sh,
            std::slice::from_ref(&event),
            &resolved,
        ));
        let sh = e.shared.lock().unwrap();
        let kind = sh
            .index
            .lookup_path(&path)
            .and_then(|id| sh.index.get(id))
            .map(|r| r.kind);
        let child = sh.index.lookup_path(&fx.path("changing/child.txt"));
        drop(sh);
        assert_eq!(kind, Some(findit_core::index::Kind::Dir));
        assert!(child.is_some());
    }

    #[test]
    fn live_rename_then_remove_in_one_batch_does_not_resurrect_destination() {
        use findit_core::delta::{FsEvent, FsEventOp};
        let fx = Fixture::new(&["before.txt"]);
        let e = fx.engine(false);
        e.wait_idle();
        e.watcher.stop();
        let from = fx.path("before.txt");
        let to = fx.path("after.txt");
        let inode = {
            let sh = e.shared.lock().unwrap();
            sh.index
                .get(sh.index.lookup_path(&from).unwrap())
                .unwrap()
                .inode
        };
        std::fs::rename(fx.root.join("before.txt"), fx.root.join("after.txt")).unwrap();
        std::fs::remove_file(fx.root.join("after.txt")).unwrap();
        let event = FsEvent {
            root_id: 0,
            event_id: 1,
            volume_id: 0,
            path: &from,
            op: FsEventOp::RenamedFrom,
            inode,
            is_dir: false,
            refresh_source: false,
        };
        e.apply_live(&[
            event.clone(),
            FsEvent {
                op: FsEventOp::RenamedTo,
                path: &to,
                ..event.clone()
            },
            FsEvent {
                op: FsEventOp::Removed,
                path: &to,
                ..event
            },
        ]);
        let sh = e.shared.lock().unwrap();
        let remains = sh.index.lookup_path(&from).is_some() || sh.index.lookup_path(&to).is_some();
        drop(sh);
        assert!(
            !remains,
            "removal after paired rename must consume the batch's new identity"
        );
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn resolved_removal_still_records_history_after_reindex_retires_identity() {
        use findit_core::delta::{FsEvent, FsEventOp};
        let fx = Fixture::new(&["retired.txt"]);
        let mut options = fx.options();
        // Keep the real watcher active for history hooks, but control delivery
        // of this event explicitly before the stream's latency expires.
        options.watcher_latency = Some(30.0);
        let e = fx.configured(options);
        e.wait_idle();
        assert!(e.watcher.is_watching());
        let path = fx.path("retired.txt");
        std::fs::remove_file(fx.root.join("retired.txt")).unwrap();
        let event = FsEvent {
            root_id: 0,
            event_id: 1,
            volume_id: 0,
            path: &path,
            op: FsEventOp::Removed,
            inode: 0,
            is_dir: false,
            refresh_source: false,
        };
        let resolved = crate::live::resolve_events(&e, std::slice::from_ref(&event));
        {
            let mut sh = e.shared.lock().unwrap();
            let id = sh.index.lookup_path(&path).unwrap();
            sh.index.tombstone(id);
        }
        assert!(
            e.history.resolve(&path).is_none(),
            "no watcher delivery before injected event"
        );
        let sh = e.shared.lock().unwrap();
        drop(crate::live::apply_fs_events(
            &e,
            sh,
            std::slice::from_ref(&event),
            &resolved,
        ));
        let recorded = e.history.resolve(&path).is_some_and(|row| row.deleted);
        e.watcher.stop();
        assert!(
            recorded,
            "a retired identity still needs its deletion history"
        );
    }

    fn full_opened_reference(sh: &Shared) -> Vec<Opened> {
        sh.frecency
            .as_ref()
            .unwrap()
            .ranked()
            .into_iter()
            .take(OPENED_CAP * 4)
            .filter_map(|mut ranked| {
                frecency::Store::resolve(&sh.index, &mut ranked.row);
                (ranked.row.id != 0).then_some(Opened {
                    path: ranked.row.path,
                    id: ranked.row.id,
                })
            })
            .take(OPENED_CAP)
            .collect()
    }

    #[test]
    fn opened_count_changes_resolve_bounded_candidates_without_sorting() {
        use findit_core::index::Kind;
        let fx = Fixture::new(&[]);
        let e = fx.engine(false);
        e.wait_idle();
        e.watcher.stop();
        let mut sh = e.shared.lock().unwrap();
        let parent = sh.index.lookup_path(&fx.path("")).unwrap();
        let mut store = frecency::Store::open(None, false).unwrap();
        let now = store.now_ms;
        for i in 0..9_999 {
            let name = format!("ranked-{i:05}.txt");
            let id = sh
                .index
                .add_record(parent, name.as_bytes(), Kind::File, 0, 1, 1);
            store.record_open_at(&fx.path(&name), id, 0, now).unwrap();
        }
        store
            .record_open_at(&fx.path("missing.txt"), 0, 0, now)
            .unwrap();
        sh.frecency = Some(store);
        e.record_count
            .store(sh.index.live_count(), Ordering::Release);
        e.sync_opened(&mut sh);
        let full_syncs = sh.opened_full_syncs;
        let mut times = Vec::new();
        for step in 0..6 {
            match step {
                0 => {
                    sh.index
                        .add_record(parent, b"unrelated.txt", Kind::File, 0, 1, 1);
                }
                1 => {
                    sh.index
                        .add_record(parent, b"missing.txt", Kind::File, 0, 1, 1);
                }
                2 => {
                    let id = sh.opened[0].id;
                    sh.index.tombstone(id);
                }
                3 => {
                    let old = sh.opened[0].path.clone();
                    let Shared { index, delta, .. } = &mut *sh;
                    assert!(delta.rename(index, &old, &fx.path("renamed.txt")));
                    // A pure rename does not change count; a simultaneous create
                    // drives the same count-triggered refresh as the old path.
                    sh.index
                        .add_record(parent, b"rename-trigger.txt", Kind::File, 0, 1, 1);
                }
                4 => {
                    let ids: Vec<_> = sh
                        .frecency
                        .as_ref()
                        .unwrap()
                        .ranked()
                        .into_iter()
                        .take(100)
                        .map(|row| row.row.id)
                        .filter(|id| *id != 0)
                        .collect();
                    for id in ids {
                        sh.index.tombstone(id);
                    }
                }
                _ => {
                    sh.index
                        .add_record(parent, b"missing.txt", Kind::File, 0, 1, 1);
                }
            }
            e.record_count
                .store(sh.index.live_count(), Ordering::Release);
            let expected = full_opened_reference(&sh);
            sh.opened_resolve_visits = 0;
            let start = Instant::now();
            e.resolve_opened(&mut sh);
            times.push(start.elapsed().as_nanos());
            println!(
                "groundwork_opened_step step={step} duration_ns={} full_syncs={}",
                times.last().unwrap(),
                sh.opened_full_syncs - full_syncs
            );
            assert_eq!(
                sh.opened, expected,
                "step {step}: same ordered live rows as full rebuild"
            );
            assert_eq!(
                sh.opened_full_syncs, full_syncs,
                "count-only change must not sort 10k rows"
            );
            assert!(sh.opened_resolve_visits <= OPENED_CAP * 4);
        }
        println!("groundwork_opened stored_rows=10000 count_refreshes=6 durations_ns={times:?}");
    }

    #[test]
    fn opened_generation_and_sixty_second_expiry_rebuild_candidates() {
        let fx = Fixture::new(&["one.txt", "two.txt"]);
        let e = fx.engine(false);
        e.wait_idle();
        e.watcher.stop();
        let mut sh = e.shared.lock().unwrap();
        let mut store = frecency::Store::open(None, false).unwrap();
        let one = sh.index.lookup_path(&fx.path("one.txt")).unwrap();
        let two = sh.index.lookup_path(&fx.path("two.txt")).unwrap();
        store.record_open(&fx.path("one.txt"), one, 0).unwrap();
        sh.frecency = Some(store);
        e.sync_opened(&mut sh);
        let initial = sh.opened_full_syncs;
        e.resolve_opened(&mut sh);
        assert_eq!(sh.opened_full_syncs, initial);
        sh.frecency
            .as_mut()
            .unwrap()
            .record_open(&fx.path("two.txt"), two, 0)
            .unwrap();
        e.resolve_opened(&mut sh);
        assert_eq!(sh.opened_full_syncs, initial + 1);
        assert_eq!(sh.opened, full_opened_reference(&sh));
        sh.opened_sync_ms -= 60_001;
        e.resolve_opened(&mut sh);
        assert_eq!(sh.opened_full_syncs, initial + 2);
        assert_eq!(sh.opened, full_opened_reference(&sh));
    }

    #[test]
    fn count_refresh_preserves_frecency_clock_and_boost() {
        use findit_core::index::Kind;
        let fx = Fixture::new(&["one.txt"]);
        let e = fx.engine(false);
        e.wait_idle();
        e.watcher.stop();
        let mut sh = e.shared.lock().unwrap();
        let id = sh.index.lookup_path(&fx.path("one.txt")).unwrap();
        let mut store = frecency::Store::open(None, false).unwrap();
        let old_clock = store.now_ms - 30_000;
        store
            .record_open_at(&fx.path("one.txt"), id, 0, old_clock)
            .unwrap();
        store.now_ms = old_clock;
        let hash = frecency::path_hash(&fx.path("one.txt"));
        let previous_boost = store.boost(hash);
        sh.frecency = Some(store);
        e.sync_opened(&mut sh);
        let parent = sh.index.lookup_path(&fx.path("")).unwrap();
        sh.index
            .add_record(parent, b"unrelated.txt", Kind::File, 0, 1, 1);
        e.record_count
            .store(sh.index.live_count(), Ordering::Release);
        e.resolve_opened(&mut sh);
        let store = sh.frecency.as_ref().unwrap();
        assert!(store.now_ms >= old_clock + 30_000);
        assert!(store.boost(hash) < previous_boost);
        assert_eq!(
            store.boost(hash).to_bits(),
            (frecency::BLEND_WEIGHT * frecency::frecency_norm(1, old_clock, store.now_ms))
                .to_bits()
        );
        assert_eq!(sh.opened, full_opened_reference(&sh));
    }

    #[test]
    fn thirty_opened_entries_cannot_refill_after_deletion() {
        let names: Vec<_> = (0..31).map(|i| format!("opened-{i:02}.txt")).collect();
        let borrowed: Vec<_> = names.iter().map(String::as_str).collect();
        let fx = Fixture::new(&borrowed);
        let e = fx.engine(false);
        e.wait_idle();
        e.watcher.stop();
        let mut sh = e.shared.lock().unwrap();
        let mut store = frecency::Store::open(None, false).unwrap();
        let now = store.now_ms;
        for name in &names {
            let path = fx.path(name);
            let id = sh.index.lookup_path(&path).unwrap();
            store.record_open_at(&path, id, 0, now).unwrap();
        }
        sh.frecency = Some(store);
        e.sync_opened(&mut sh);
        let mut shortcut = sh.opened.clone();
        let deleted = shortcut[0].id;
        sh.index.tombstone(deleted);
        for row in &mut shortcut {
            if row.id == 0 || sh.index.get(row.id).is_none() {
                row.id = sh.index.lookup_path(&row.path).unwrap_or(0);
            }
        }
        shortcut.retain(|row| row.id != 0);
        e.sync_opened(&mut sh);
        let full = sh.opened.clone();
        drop(sh);
        assert_eq!(shortcut.len(), 29);
        assert_eq!(full.len(), 30);
        assert_ne!(
            shortcut, full,
            "literal 30-entry shortcut loses the next ranked live row"
        );
    }

    #[test]
    fn cancellation_is_monotonic_and_keeps_overlay_and_adhoc_ranges_independent() {
        let fx = Fixture::new(&["quartz.txt"]);
        let e = fx.engine(false);
        e.wait_idle();
        let high = 1u64 << 62;
        e.cancel(41);
        let old = e.query_with_id(b"quartz", 41);
        let next = e.query_with_id(b"quartz", 42);
        let adhoc = e.query_with_id(b"quartz", high + 1);
        e.cancel(9); // An older cancellation cannot lower the cutoff.
        let still_old = e.query_with_id(b"quartz", 40);
        e.cancel(high + 1);
        let old_adhoc = e.query_with_id(b"quartz", high + 1);
        let still_overlay = e.query_with_id(b"quartz", 42);
        let next_adhoc = e.query_with_id(b"quartz", high + 2);
        e.cancel(u64::MAX); // Saturating increment, never wraps; MAX is exempt.
        let last_adhoc = e.query_with_id(b"quartz", u64::MAX - 1);
        let cli = e.query(b"quartz");
        assert!(matches!(old, Err(Canceled)));
        assert!(matches!(still_old, Err(Canceled)));
        assert!(matches!(old_adhoc, Err(Canceled)));
        assert!(matches!(last_adhoc, Err(Canceled)));
        for result in [next, adhoc, still_overlay, next_adhoc] {
            assert_eq!(result.unwrap().items.len(), 1);
        }
        assert_eq!(cli.items.len(), 1);
    }

    #[test]
    fn million_record_regex_cancels_within_five_milliseconds() {
        let fx = Fixture::new(&[]);
        let e = fx.engine(false);
        e.wait_idle();
        e.watcher.stop();
        {
            let mut sh = e.shared.lock().unwrap();
            let parent = sh.index.lookup_path(&fx.path("")).unwrap();
            for i in 0..1_000_000 {
                sh.index.add_record(
                    parent,
                    format!("record{i:07}").as_bytes(),
                    findit_core::index::Kind::File,
                    0,
                    1,
                    1,
                );
            }
            sh.index.refresh_recents();
        }
        let worker_engine = e.0.clone();
        let worker =
            std::thread::spawn(move || worker_engine.query_with_id(b"re:^[a-z]+[0-9]+$", 7));
        let deadline = Instant::now() + Duration::from_secs(10);
        while e.filter_scan_visits.load(Ordering::Acquire) < 8192 && Instant::now() < deadline {
            std::thread::yield_now();
        }
        let visits = e.filter_scan_visits.load(Ordering::Acquire);
        let start = Instant::now();
        e.cancel(7);
        let result = worker.join().unwrap();
        let elapsed = start.elapsed();
        println!(
            "groundwork_cancel records=1000000 visited_before_cancel={visits} return_ns={}",
            elapsed.as_nanos()
        );
        assert!(visits >= 8192, "cancel during the actual filter scan");
        assert!(matches!(result, Err(Canceled)));
        assert!(
            elapsed <= Duration::from_millis(5),
            "cancel return {elapsed:?}"
        );
    }

    fn create_directory_event<'a>(path: &'a [u8]) -> findit_core::delta::FsEvent<'a> {
        findit_core::delta::FsEvent {
            root_id: 0,
            op: findit_core::delta::FsEventOp::Created,
            path,
            event_id: 1,
            inode: 0,
            volume_id: 0,
            is_dir: true,
            refresh_source: false,
        }
    }

    #[test]
    fn thousand_fresh_directories_in_half_million_index_never_sweep() {
        use findit_core::index::Kind;
        let fx = Fixture::new(&[]);
        std::fs::create_dir(fx.root.join("fresh")).unwrap();
        let optimized = fx.engine(false);
        let reference = fx.engine(false);
        for e in [&optimized, &reference] {
            e.wait_idle();
            e.watcher.stop();
            let mut sh = e.shared.lock().unwrap();
            let root = sh.index.lookup_path(&fx.path("")).unwrap();
            for i in 0..500_000 {
                sh.index.add_record(
                    root,
                    format!("synthetic-{i:06}.txt").as_bytes(),
                    Kind::File,
                    0,
                    1,
                    1,
                );
            }
            e.sweep_unseen_calls.store(0, Ordering::Relaxed);
        }
        for i in 0..1000 {
            let name = format!("fresh/created-{i:04}");
            std::fs::create_dir(fx.root.join(&name)).unwrap();
            let p = fx.path(&name);
            let events = [create_directory_event(&p)];
            for (e, run) in [(&optimized, true), (&reference, false)] {
                let resolved = crate::live::resolve_events(e, &events);
                let sh = e.shared.lock().unwrap();
                let mut sh = crate::live::apply_fs_events(e, sh, &events, &resolved);
                // Take the queue while holding shared so maintenance cannot race us.
                let rescan = sh.rescan_queue.remove(0);
                if run {
                    e.walk_active.fetch_add(1, Ordering::AcqRel);
                }
                drop(sh);
                if run {
                    crate::walk::run_job(&e.0, &rescan.into_job());
                    e.walk_active.fetch_sub(1, Ordering::AcqRel);
                }
            }
            assert_eq!(
                optimized.sweep_unseen_calls.load(Ordering::Relaxed),
                0,
                "fresh job {i} swept"
            );
        }
        // A batched old reconcile gives the identical final reference without
        // repeating a 500k scan 1000 times in every workspace test invocation.
        crate::walk::run_job(
            &reference.0,
            &Job {
                mode: crate::walk::Mode::Reconcile,
                subtree: Some(fx.path("fresh")),
            },
        );
        assert_eq!(reference.sweep_unseen_calls.load(Ordering::Relaxed), 1);
        let a = optimized.shared.lock().unwrap();
        let b = reference.shared.lock().unwrap();
        // Name the first differences: this comparison has failed once on a
        // CI runner and never locally.
        // The root's own record is left out: a watcher event for the fixture
        // root that lands before `watcher.stop()` fills in its inode on one
        // engine and not the other (seen on CI: inode 0 against 3043120),
        // which has nothing to do with Populate against Reconcile.
        let root = a.index.lookup_path(&fx.path("")).unwrap();
        let differing: Vec<String> = (1..=a.index.count().max(b.index.count()))
            .filter(|&id| id != root)
            .filter(|&id| {
                a.index.get(id) != b.index.get(id)
                    || a.index.path_alloc(id) != b.index.path_alloc(id)
            })
            .take(5)
            .map(|id| {
                format!(
                    "{id}: {:?} {:?} vs {:?} {:?}",
                    a.index
                        .path_alloc(id)
                        .map(|p| String::from_utf8_lossy(&p).into_owned()),
                    a.index.get(id),
                    b.index
                        .path_alloc(id)
                        .map(|p| String::from_utf8_lossy(&p).into_owned()),
                    b.index.get(id)
                )
            })
            .collect();
        let counts = (a.index.count(), b.index.count());
        drop(a);
        drop(b);
        assert!(
            differing.is_empty() && counts.0 == counts.1,
            "record sets including metadata match old reconcile: counts {counts:?}, first differences {differing:#?}"
        );
        for q in [
            b"created".as_slice(),
            b"created-0050",
            b"fresh",
            b"type:folder",
        ] {
            let a = optimized.query(q);
            let b = reference.query(q);
            assert_eq!(a.items, b.items);
            assert_eq!(a.path_blob, b.path_blob);
            assert_eq!(a.spans, b.spans);
        }
        println!("groundwork_populate records=500000 directories=1000 sweeps=0 reference_sweeps=1");
    }

    #[test]
    fn moved_in_fresh_directory_populates_all_hundred_files() {
        let fx = Fixture::new(&[]);
        let outside = Fixture::new(&[]);
        std::fs::create_dir(outside.root.join("incoming")).unwrap();
        for i in 0..100 {
            outside.write(&format!("incoming/item-{i:03}.txt"), b"fixture");
        }
        let mut options = fx.options();
        options.max_results = 100;
        let e = fx.configured(options);
        e.wait_idle();
        e.watcher.stop();
        e.sweep_unseen_calls.store(0, Ordering::Relaxed);
        std::fs::rename(outside.root.join("incoming"), fx.root.join("incoming")).unwrap();
        let p = fx.path("incoming");
        e.apply_live(&[create_directory_event(&p)]);
        e.wait_idle();
        let sh = e.shared.lock().unwrap();
        let all = (0..100).all(|i| {
            sh.index
                .lookup_path(&fx.path(&format!("incoming/item-{i:03}.txt")))
                .is_some()
        });
        let inserts = sh.delta.stats.inserts;
        drop(sh);
        assert!(all);
        assert!(
            inserts >= 101,
            "populate preserves reconcile delta accounting"
        );
        assert_eq!(e.sweep_unseen_calls.load(Ordering::Relaxed), 0);
        assert_eq!(e.query(b"item-").items.len(), 100);
    }

    /// L-05: a moved-in tree whose deepest directory event is applied first.
    /// The ancestor that `ensure_dir` inserts for it must be populated too,
    /// whatever the event order.
    #[test]
    fn l05_deepest_first_move_in_populates_the_ancestor_inserted_for_a_descendant() {
        for deepest_first in [true, false] {
            let fx = Fixture::new(&["seed.txt"]);
            let outside = Fixture::new(&[]);
            outside.write("incoming/nested/live_imported.txt", b"x");
            outside.write("incoming/other.txt", b"x");
            let e = fx.configured(fx.options());
            e.wait_idle();
            e.watcher.stop();
            std::fs::rename(outside.root.join("incoming"), fx.root.join("incoming")).unwrap();
            let (nested, incoming) = (fx.path("incoming/nested"), fx.path("incoming"));
            let order: [&[u8]; 2] = if deepest_first {
                [&nested, &incoming]
            } else {
                [&incoming, &nested]
            };
            for p in order {
                e.apply_live(&[create_directory_event(p)]);
            }
            e.wait_idle();
            let found = |q: &[u8]| e.query(q).items.len();
            assert_eq!(
                found(b"other.txt"),
                1,
                "direct child, deepest_first={deepest_first}"
            );
            assert_eq!(
                found(b"live_imported"),
                1,
                "nested child, deepest_first={deepest_first}"
            );
            let sh = e.shared.lock().unwrap();
            assert!(
                sh.index
                    .lookup_path(&fx.path("incoming/other.txt"))
                    .is_some()
            );
        }
    }

    /// L-09: the two outcomes of a walk racing live events, a removed name
    /// re-inserted from an earlier listing and a live-created name swept, are
    /// both repaired when the walk that overlapped them finishes.
    #[test]
    fn l09_walk_overlap_recheck_repairs_resurrected_and_swept_names() {
        use findit_core::delta::{FsEvent, FsEventOp, NewRecord};
        let fx = Fixture::new(&["keep.txt", "gone.txt"]);
        let e = fx.configured(fx.options());
        e.wait_idle();
        e.watcher.stop();
        fn ev(op: FsEventOp, path: &[u8]) -> FsEvent<'_> {
            FsEvent {
                root_id: 0,
                op,
                path,
                event_id: 1,
                inode: 0,
                volume_id: 0,
                is_dir: false,
                refresh_source: false,
            }
        }
        crate::overlap::begin(&e, None, false); // a root walk is now "in progress"
        std::fs::remove_file(fx.root.join("gone.txt")).unwrap();
        fx.write("arrived.txt", b"x");
        let (gone, arrived) = (fx.path("gone.txt"), fx.path("arrived.txt"));
        e.apply_live(&[
            ev(FsEventOp::Removed, &gone),
            ev(FsEventOp::Created, &arrived),
        ]);
        {
            // What the racing walk then does with its earlier listing.
            let mut sh = e.shared.lock().unwrap();
            let Shared { index, delta, .. } = &mut *sh;
            delta
                .insert(
                    index,
                    NewRecord {
                        parent_path: &fx.path(""),
                        name: b"gone.txt",
                        kind: findit_core::index::Kind::File,
                        flags: 0,
                        size: 0,
                        mtime_ns: 1,
                        inode: 0,
                        volume_id: 0,
                    },
                )
                .unwrap();
            assert!(delta.remove(index, &arrived));
        }
        assert_eq!(e.query(b"gone").items.len(), 1, "stale before the re-check");
        assert_eq!(
            e.query(b"arrived").items.len(),
            0,
            "missing before the re-check"
        );
        assert_eq!(crate::overlap::finish(&e, true, true), 2);
        assert_eq!(e.query(b"gone").items.len(), 0);
        assert_eq!(e.query(b"arrived").items.len(), 1);
        assert_eq!(e.query(b"keep").items.len(), 1);
        assert!(!e.index_diverged.load(Ordering::Acquire));
        // Outside the walk's scope, or with no walk running, nothing is noted.
        crate::overlap::begin(&e, Some(&fx.path("sub")), false);
        e.apply_live(&[ev(FsEventOp::Created, &arrived)]);
        assert_eq!(crate::overlap::finish(&e, true, false), 0);
        e.apply_live(&[ev(FsEventOp::Created, &arrived)]);
        assert_eq!(crate::overlap::finish(&e, true, true), 0);
    }

    /// rfrust M3: the walk-overlap re-check applies its synthetic events
    /// without history, in chunks; real FSEvents batches applied between
    /// those chunks still record their history (the mute used to be a global
    /// flag set around the whole re-check, outside the overlap lock).
    #[test]
    #[cfg(target_os = "macos")]
    fn renames_applied_during_the_overlap_recheck_keep_their_history() {
        use findit_core::delta::{FsEvent, FsEventOp};
        use std::os::unix::fs::MetadataExt;
        const N: usize = 120;
        let names: Vec<String> = (0..N).map(|i| format!("from{i:03}.txt")).collect();
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let fx = Fixture::new(&refs);
        let mut options = fx.options();
        // History records live renames only while a watcher is active.
        options.watcher_latency = Some(30.0);
        let e = fx.configured(options);
        e.wait_idle();
        assert!(e.watcher.is_watching());
        // Delayed FSEvents for setup files are valid. Limit the synthetic walk
        // to the ghost subtree, so only the intended paths enter its count.
        crate::overlap::begin(&e, Some(&fx.path("ghosts")), false);
        let ghosts: Vec<Vec<u8>> = (0..3 * 4096)
            .map(|i| fx.path(&format!("ghosts/ghost{i:05}.txt")))
            .collect();
        for chunk in ghosts.chunks(512) {
            let evs: Vec<FsEvent> = chunk
                .iter()
                .map(|p| FsEvent {
                    root_id: 0,
                    op: FsEventOp::Removed,
                    path: p,
                    event_id: 1,
                    inode: 0,
                    volume_id: 0,
                    is_dir: false,
                    refresh_source: false,
                })
                .collect();
            e.apply_live(&evs);
        }
        let mut next = 0;
        let checked = crate::overlap::finish_with(&e, true, false, || {
            // Deliver half the real renames at each of the two boundaries.
            // The walk has stopped recording paths but is still rechecking.
            for i in next..next + N / 2 {
                let from = fx.root.join(format!("from{i:03}.txt"));
                let to = fx.root.join(format!("to{i:03}.txt"));
                std::fs::rename(&from, &to).unwrap();
                let inode = std::fs::metadata(&to).unwrap().ino();
                let ev = |op, path| FsEvent {
                    root_id: 0,
                    op,
                    path,
                    event_id: 2,
                    inode,
                    volume_id: 0,
                    is_dir: false,
                    refresh_source: false,
                };
                e.apply_live(&[
                    ev(FsEventOp::RenamedFrom, from.as_os_str().as_bytes()),
                    ev(FsEventOp::RenamedTo, to.as_os_str().as_bytes()),
                ]);
            }
            next += N / 2;
        });
        assert_eq!(checked, ghosts.len());
        assert_eq!(next, N);
        for i in 0..N {
            let from = format!("from{i:03}.txt");
            let to = format!("to{i:03}.txt");
            assert_eq!(
                e.history.resolve(&fx.path(&from)).map(|r| r.path),
                Some(fx.path(&to)),
                "lost history for {from}"
            );
            assert!(fx.has(&e.query(to.as_bytes()), &to), "missing {to}");
            assert!(!fx.has(&e.query(from.as_bytes()), &from), "stale {from}");
        }
        e.watcher.stop();
    }

    /// rfrust M2: the walk-overlap re-check resolves a path longer than
    /// `PATH_MAX` relatively; it used to read as absent and remove the file.
    #[test]
    fn overlap_recheck_keeps_a_file_deeper_than_path_max() {
        use findit_core::delta::{FsEvent, FsEventOp};
        let fx = Fixture::new(&[]);
        let script = "cd \"$1\" && i=0; while [ $i -lt 110 ]; do mkdir -p deeplevel && cd deeplevel || exit 1; i=$((i+1)); done; echo hi > deep-overlap.txt";
        assert!(
            std::process::Command::new("/bin/sh")
                .args(["-c", script, "sh"])
                .arg(&fx.root)
                .status()
                .unwrap()
                .success()
        );
        let mut file = fx.root.as_os_str().as_bytes().to_vec();
        for _ in 0..110 {
            file.extend_from_slice(b"/deeplevel");
        }
        file.extend_from_slice(b"/deep-overlap.txt");
        assert!(file.len() > 1100);
        let e = fx.configured(fx.options());
        e.wait_idle();
        e.watcher.stop();
        assert_eq!(e.query(b"deep-overlap").items.len(), 1);
        crate::overlap::begin(&e, None, false);
        e.apply_live(&[FsEvent {
            root_id: 0,
            op: FsEventOp::Modified,
            path: &file,
            event_id: 1,
            inode: 0,
            volume_id: 0,
            is_dir: false,
            refresh_source: false,
        }]);
        assert_eq!(crate::overlap::finish(&e, true, true), 1);
        assert_eq!(
            e.query(b"deep-overlap").items.len(),
            1,
            "kept by the re-check"
        );
    }

    /// L-09: events held back during a full walk get their folders
    /// reconciled after it, and mark the index diverged (no FSEvents cursor
    /// in snapshots) until a reconcile walk of every root completes.
    #[test]
    fn l09_events_held_during_a_full_walk_reconcile_their_folders_and_mark_divergence() {
        let fx = Fixture::new(&["sub/a.txt"]);
        let e = fx.configured(fx.options());
        e.wait_idle();
        e.watcher.stop();
        let raw = |rel: &str| findit_sys::fsevents::Raw {
            path: String::from_utf8(fx.path(rel)).unwrap(),
            flags: 0,
            id: 1,
            root: 0,
            inode: 0,
        };
        crate::overlap::begin(&e, None, true);
        crate::overlap::note_held(&e, &[raw("sub/new.txt"), raw("sub/other.txt")]);
        fx.write("sub/new.txt", b"x"); // what the held events describe
        crate::overlap::finish(&e, true, true);
        assert!(e.index_diverged.load(Ordering::Acquire));
        {
            let sh = e.shared.lock().unwrap();
            let queued: Vec<_> = sh.rescan_queue.iter().map(|r| r.path.clone()).collect();
            assert_eq!(queued, vec![Some(fx.path("sub"))]);
        }
        e.wait_idle();
        assert_eq!(e.query(b"new.txt").items.len(), 1, "reconciled from disk");
        // A completed reconcile walk of every root clears the mark.
        crate::overlap::begin(&e, None, false);
        crate::overlap::finish(&e, true, true);
        assert!(!e.index_diverged.load(Ordering::Acquire));
        // Without held events a full walk leaves the mark clear.
        crate::overlap::begin(&e, None, true);
        crate::overlap::finish(&e, true, true);
        assert!(!e.index_diverged.load(Ordering::Acquire));
    }

    /// L-09 under real churn: files created, renamed and deleted while the
    /// startup walk runs. Once churn stops and the engine is idle, the index
    /// matches the disk exactly, and so does a replay restart.
    #[test]
    fn l09_churn_during_the_startup_walk_converges_once_quiet() {
        let fx = Fixture::new(&[]);
        for d in 0..60 {
            for f in 0..60 {
                fx.write(&format!("bulk{d}/f{f}.txt"), b"");
            }
        }
        std::fs::create_dir(fx.root.join("churn")).unwrap();
        let support = tempfile::tempdir().unwrap();
        let mut options = fx.options();
        options.persist = true;
        options.app_support_dir = Some(support.path().as_os_str().as_bytes().to_vec());
        options.watcher_latency = Some(0.02);
        let churn_dir = fx.root.join("churn");
        let stop = Arc::new(AtomicBool::new(false));
        let worker = {
            let stop = stop.clone();
            let dir = churn_dir.clone();
            std::thread::spawn(move || {
                let (mut live, mut n, mut seed) = (Vec::new(), 0u32, 7u64);
                while !stop.load(Ordering::Acquire) {
                    seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                    let c = (seed >> 33) % 10;
                    if c < 5 && live.len() < 120 || live.is_empty() {
                        let p = dir.join(format!("churnfile{n:05}.txt"));
                        std::fs::write(&p, b"x").unwrap();
                        live.push(p);
                        n += 1;
                    } else if c < 8 {
                        let i = (seed >> 13) as usize % live.len();
                        let to = live[i].with_extension("r.txt");
                        std::fs::rename(&live[i], &to).unwrap();
                        live[i] = to;
                    } else {
                        let i = (seed >> 13) as usize % live.len();
                        std::fs::remove_file(live.swap_remove(i)).unwrap();
                    }
                    std::thread::sleep(Duration::from_micros(300));
                }
            })
        };
        std::thread::sleep(Duration::from_millis(20));
        let e = fx.configured(options.clone());
        e.wait_idle();
        stop.store(true, Ordering::Release);
        worker.join().unwrap();
        let truth = || {
            let mut v: Vec<Vec<u8>> = std::fs::read_dir(&churn_dir)
                .unwrap()
                .map(|d| d.unwrap().path().as_os_str().as_bytes().to_vec())
                .collect();
            v.sort();
            v
        };
        let indexed = |e: &Engine| {
            let sh = e.shared.lock().unwrap();
            let churn = sh.index.lookup_path(&fx.path("churn")).unwrap();
            let mut v = Vec::new();
            for id in 1..=sh.index.count() {
                if let Some(r) = sh.index.get(id)
                    && r.parent_id == churn
                {
                    v.push(sh.index.path_alloc(id).unwrap());
                }
            }
            v.sort();
            v
        };
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            e.watcher.flush_sync(1500);
            e.wait_idle();
            if indexed(&e) == truth() || Instant::now() > deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert_eq!(indexed(&e), truth(), "live index after churn");
        drop(e);
        let again = fx.configured(options);
        again.wait_idle();
        assert_eq!(indexed(&again), truth(), "restart after churn");
    }

    /// M2-104 bug 4: unreadable folders are counted and reported after the
    /// walk, and a folder whose access is revoked later is found from its
    /// live event; restoring access clears it.
    #[test]
    fn unreadable_folders_are_counted_reported_and_tracked_live() {
        use findit_core::delta::{FsEvent, FsEventOp};
        use std::os::unix::fs::PermissionsExt;
        let fx = Fixture::new(&["locked/inner/a.txt", "later/b.txt", "open/c.txt"]);
        let mode = |rel: &str, m: u32| {
            std::fs::set_permissions(fx.root.join(rel), std::fs::Permissions::from_mode(m)).unwrap()
        };
        mode("locked", 0o000);
        let e = fx.configured(fx.options());
        e.wait_idle();
        e.watcher.stop();
        let (n, sample) = e.unreadable_dirs(5);
        assert_eq!((n, sample), (1, vec![fx.path("locked")]));
        assert_eq!(e.dirs_unreadable.load(Ordering::Acquire), 1);
        assert!(
            e.message_str().contains("1 unreadable folders skipped"),
            "{}",
            e.message_str()
        );
        fn dir_event(p: &[u8]) -> Vec<FsEvent<'_>> {
            vec![FsEvent {
                root_id: 0,
                op: FsEventOp::Modified,
                path: p,
                event_id: 1,
                inode: 0,
                volume_id: 0,
                is_dir: true,
                refresh_source: false,
            }]
        }
        mode("later", 0o000);
        let later = fx.path("later");
        e.apply_live(&dir_event(&later));
        e.wait_idle();
        let (n, _) = e.unreadable_dirs(5);
        mode("later", 0o755);
        mode("locked", 0o755);
        assert_eq!(n, 2, "revoked access found from the live event");
        assert_eq!(e.dirs_unreadable.load(Ordering::Acquire), 2);
        e.apply_live(&dir_event(&later));
        e.wait_idle();
        assert_eq!(e.unreadable_dirs(5).0, 1);
        assert_eq!(e.dirs_unreadable.load(Ordering::Acquire), 1);
    }

    #[test]
    fn rescan_freshness_coalesces_without_losing_required_sweeps() {
        let fx = Fixture::new(&["parent/old.txt"]);
        let e = fx.engine(false);
        e.wait_idle();
        e.watcher.stop();
        let parent = fx.path("parent");
        let child = fx.path("parent/new");
        let mut sh = e.shared.lock().unwrap();
        e.enqueue_rescan_with_fresh(&mut sh, &parent, false);
        e.enqueue_rescan_with_fresh(&mut sh, &child, true);
        let ancestor_wins = sh.rescan_queue.clone();
        sh.rescan_queue.clear();
        e.enqueue_rescan_with_fresh(&mut sh, &child, false);
        e.enqueue_rescan_with_fresh(&mut sh, &parent, true);
        let replacement_downgraded = sh.rescan_queue.clone();
        sh.rescan_queue.clear();
        e.enqueue_rescan_with_fresh(&mut sh, &child, true);
        e.enqueue_rescan_with_fresh(&mut sh, &parent, true);
        let all_fresh = sh.rescan_queue.clone();
        e.enqueue_rescan_with_fresh(&mut sh, &child, false);
        let nonfresh_request_downgrades = sh.rescan_queue.clone();
        Engine::enqueue_full_rescan(&mut sh);
        let full = sh.rescan_queue.clone();
        sh.rescan_queue.clear();
        e.enqueue_rescan_with_fresh(&mut sh, &parent, false);
        e.enqueue_rescan_with_fresh(&mut sh, &child, true);
        let job = sh.rescan_queue.remove(0).into_job();
        e.walk_active.fetch_add(1, Ordering::AcqRel);
        drop(sh);
        assert_eq!(
            ancestor_wins,
            vec![Rescan {
                path: Some(parent.clone()),
                fresh: false
            }]
        );
        assert_eq!(replacement_downgraded, ancestor_wins);
        assert_eq!(
            all_fresh,
            vec![Rescan {
                path: Some(parent),
                fresh: true
            }]
        );
        assert_eq!(nonfresh_request_downgrades, ancestor_wins);
        assert_eq!(full, vec![Rescan::default()]);
        std::fs::remove_file(fx.root.join("parent/old.txt")).unwrap();
        e.sweep_unseen_calls.store(0, Ordering::Relaxed);
        crate::walk::run_job(&e.0, &job);
        e.walk_active.fetch_sub(1, Ordering::AcqRel);
        assert_eq!(e.sweep_unseen_calls.load(Ordering::Relaxed), 1);
        let missing = e
            .shared
            .lock()
            .unwrap()
            .index
            .lookup_path(&fx.path("parent/old.txt"))
            .is_none();
        assert!(
            missing,
            "coalesced nonfresh ancestor still removes vanished descendants"
        );
    }

    /// L-02 root cause, deterministically: FSEvents delivered the temp swap
    /// (`alpha`→`temporary`, `beta`→`alpha`, `temporary`→`beta`) in two
    /// callbacks, `[alpha, temporary]` then `[beta, alpha, temporary, beta]`
    /// (or `[beta, alpha, beta]`), each classified against the *final* disk.
    /// Applied as delivered, the file now at `beta.h` lost its first hop
    /// (lineage 1 rename, or 0). With the watcher's hold (a batch the
    /// filesystem is ahead of waits for the rest of the burst) both hops stay.
    #[cfg(target_os = "macos")]
    #[test]
    fn l02_swap_split_across_deliveries_keeps_both_rename_hops() {
        use findit_sys::fsevents::{
            BatchPreparation, BuildOptions, Raw, build_batch, events, flag, observe,
        };
        use std::os::unix::fs::MetadataExt;
        let renames = |hold: bool, second: &[usize]| -> usize {
            let fx = Fixture::new(&["alpha.h", "beta.h"]);
            let e = fx.configured(fx.options());
            e.wait_idle();
            // History records only while a watcher runs; watch an unrelated
            // folder so no real event for this tree races the injected ones.
            e.watcher.stop();
            let elsewhere = tempfile::tempdir().unwrap();
            e.watcher
                .start(&[elsewhere
                    .path()
                    .canonicalize()
                    .unwrap()
                    .as_os_str()
                    .as_bytes()
                    .to_vec()])
                .unwrap();
            let root = fx.root.to_str().unwrap().to_owned();
            let p = |n: &str| format!("{root}/{n}");
            let a = std::fs::metadata(p("alpha.h")).unwrap().ino();
            let b = std::fs::metadata(p("beta.h")).unwrap().ino();
            std::fs::rename(p("alpha.h"), p("temporary.h")).unwrap();
            std::fs::rename(p("beta.h"), p("alpha.h")).unwrap();
            std::fs::rename(p("temporary.h"), p("beta.h")).unwrap();
            let all = [
                ("alpha.h", a),
                ("temporary.h", a),
                ("beta.h", b),
                ("alpha.h", b),
                ("temporary.h", a),
                ("beta.h", a),
            ];
            let raw = |i: usize| Raw {
                root: 0,
                path: p(all[i].0),
                flags: flag::RENAMED | flag::IS_FILE,
                id: i as u64 + 1,
                inode: all[i].1,
            };
            let deliveries: [Vec<Raw>; 2] = [
                vec![raw(0), raw(1)],
                second.iter().map(|&i| raw(i)).collect(),
            ];
            let mut pending: Vec<Raw> = Vec::new();
            for (n, delivery) in deliveries.into_iter().enumerate() {
                pending.extend(delivery);
                // Worker::flush, step by step, against the real engine.
                let BatchPreparation::Ready(prior) =
                    crate::fsevents::prepare_batch(&e, &mut pending, std::slice::from_ref(&root))
                else {
                    panic!("engine not ready");
                };
                let observed = observe(&pending);
                let last = n == 1;
                if hold && !last && findit_sys::fsevents::ahead_of_events(&pending, &observed) {
                    continue; // held: the next delivery joins this batch
                }
                let batch = build_batch(
                    &pending,
                    std::slice::from_ref(&root),
                    &[false],
                    BuildOptions {
                        observed: Some(&observed),
                        prior: Some(&prior),
                    },
                );
                e.apply_live(&events(&batch));
                pending.clear();
            }
            assert_eq!(e.query(b"alpha").items.len(), 1);
            assert_eq!(e.query(b"beta").items.len(), 1);
            assert_eq!(e.query(b"temporary").items.len(), 0);
            let lineage = e.history.lineage_json(p("beta.h").as_bytes());
            e.watcher.stop();
            let _ = std::fs::remove_dir_all(&fx.root);
            lineage.matches("\"kind\":\"rename\"").count()
        };
        // Both delivery shapes seen in the failing trials, before the fix.
        assert_eq!(renames(false, &[2, 3, 4, 5]), 1, "reproduces: one hop lost");
        assert_eq!(renames(false, &[2, 3, 5]), 0, "reproduces: both hops lost");
        // With the hold.
        assert_eq!(renames(true, &[2, 3, 4, 5]), 2);
        assert_eq!(renames(true, &[2, 3, 5]), 2);
    }

    struct Fixture {
        root: PathBuf,
    }
    impl Fixture {
        fn new(files: &[&str]) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let root = std::env::temp_dir().join(format!(
                "findit-fixture-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir(&root).unwrap();
            let fx = Self {
                root: root.canonicalize().unwrap(),
            };
            for f in files {
                fx.write(f, b"");
            }
            fx
        }
        fn path(&self, name: &str) -> Vec<u8> {
            self.root.join(name).as_os_str().as_bytes().to_vec()
        }
        fn write(&self, name: &str, body: &[u8]) {
            let p = self.root.join(name);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, body).unwrap();
        }
        fn options(&self) -> Options {
            Options::new(vec![self.path("")])
        }
        fn configured(&self, opts: Options) -> Running {
            let e = Engine::create(opts).unwrap();
            e.wait_ready();
            Running(e)
        }
        fn engine(&self, hidden: bool) -> Running {
            let mut o = self.options();
            o.index_hidden_files = hidden;
            self.configured(o)
        }
        fn rel<'a>(&self, r: &'a SearchResult, i: usize) -> &'a [u8] {
            let p = path(r, i);
            let root = self.root.as_os_str().as_bytes();
            if p.starts_with(root) && p.len() > root.len() {
                &p[root.len() + 1..]
            } else {
                p
            }
        }
        fn pos(&self, r: &SearchResult, want: &str) -> Option<usize> {
            (0..r.items.len()).find(|&i| self.rel(r, i) == want.as_bytes())
        }
        fn has(&self, r: &SearchResult, want: &str) -> bool {
            self.pos(r, want).is_some()
        }
        fn matches(&self, e: &Engine, q: &str, yes: &[&str], no: &[&str]) -> SearchResult {
            let r = e.query(q.as_bytes());
            for p in yes {
                assert!(self.has(&r, p), "{q}: missing {p}");
            }
            for p in no {
                assert!(!self.has(&r, p), "{q}: unexpected {p}");
            }
            r
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }
    fn path(r: &SearchResult, i: usize) -> &[u8] {
        let h = &r.items[i];
        &r.path_blob[h.path_off as usize..(h.path_off + h.path_len) as usize]
    }
    fn basename(r: &SearchResult, i: usize) -> &[u8] {
        findit_core::score::path_basename(path(r, i))
    }
    fn spans(r: &SearchResult, i: usize) -> &[crate::search::Span] {
        let h = &r.items[i];
        &r.spans[h.spans_off as usize..(h.spans_off + h.spans_len) as usize]
    }
    fn span_text(r: &SearchResult, i: usize, sp: &crate::search::Span) -> Vec<u8> {
        let p = path(r, i);
        let field = match sp.field {
            0 => basename(r, i),
            1 => findit_core::score::path_basename(
                findit_core::score::path_dirname(p).unwrap_or(b""),
            ),
            _ => p,
        };
        field[sp.start as usize..(sp.start as usize + sp.len as usize)].to_vec()
    }
    #[test]
    fn reused_search_scratch_does_not_leak_filters_errors_or_atoms() {
        let fx = Fixture::new(&["docs/alpha.txt", "other/alpha.md", "docs/beta.txt"]);
        let e = fx.engine(false);
        let invalid = e.query(b"alpha re:[");
        assert_ne!(invalid.filter_error, 0);
        let text = fx.matches(
            &e,
            r"alpha re:^alpha\.txt$",
            &["docs/alpha.txt"],
            &["other/alpha.md"],
        );
        assert_eq!(text.filter_error, 0);
        fx.matches(&e, "alpha", &["docs/alpha.txt", "other/alpha.md"], &[]);
        fx.matches(&e, "alpha ext:md", &["other/alpha.md"], &["docs/alpha.txt"]);
        fx.matches(
            &e,
            "beta",
            &["docs/beta.txt"],
            &["docs/alpha.txt", "other/alpha.md"],
        );
        fx.matches(
            &e,
            "",
            &["docs/alpha.txt", "other/alpha.md", "docs/beta.txt"],
            &[],
        );
    }

    #[test]
    fn live_create_rename_delete_is_searchable_without_restart() {
        let fx = Fixture::new(&["seed.txt"]);
        let e = fx.engine(false);
        e.wait_idle();
        std::fs::write(fx.root.join("live_needle.txt"), b"live").unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(4);
        while !fx.has(&e.query(b"live_needle"), "live_needle.txt") {
            assert!(
                std::time::Instant::now() < deadline,
                "live create not indexed"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        std::fs::rename(
            fx.root.join("live_needle.txt"),
            fx.root.join("renamed_needle.txt"),
        )
        .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(4);
        while !fx.has(&e.query(b"renamed_needle"), "renamed_needle.txt")
            || fx.has(&e.query(b"live_needle"), "live_needle.txt")
        {
            assert!(
                std::time::Instant::now() < deadline,
                "live rename not applied"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        std::fs::remove_file(fx.root.join("renamed_needle.txt")).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(4);
        while fx.has(&e.query(b"renamed_needle"), "renamed_needle.txt") {
            assert!(
                std::time::Instant::now() < deadline,
                "live delete not applied"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[test] // Zig 56-71
    fn and_any_order() {
        let fx = Fixture::new(&["bar/foo.txt", "FooBar.swift", "foo_bar.c", "foo.txt"]);
        let e = fx.engine(false);
        let r = fx.matches(
            &e,
            "foo bar",
            &["bar/foo.txt", "FooBar.swift", "foo_bar.c"],
            &["foo.txt"],
        );
        assert_eq!(r.items.len(), e.query(b"BAR foo").items.len());
    }
    #[test] // Zig 73-84
    fn path_component_survives_scoring() {
        let fx = Fixture::new(&["src/foo/bar.rs", "other/bar.rs", "src/baz.rs"]);
        let e = fx.engine(false);
        let r = fx.matches(&e, "src bar", &["src/foo/bar.rs"], &["other/bar.rs"]);
        assert_eq!(fx.rel(&r, 0), b"src/foo/bar.rs");
        assert!(r.items[0].score > 0);
    }
    #[test] // Zig 86-107
    fn one_byte_atoms() {
        let fx = Fixture::new(&["foo", "xfoo", "alpha.txt", "beta.txt"]);
        let e = fx.engine(false);
        let all = e.query(b"foo");
        let sub = e.query(b"a foo");
        assert!(sub.items.len() <= all.items.len());
        for i in 0..sub.items.len() {
            assert!((0..all.items.len()).any(|j| path(&all, j) == path(&sub, i)));
            assert!(path(&sub, i).contains(&b'a'));
        }
        let solo = e.query(b"a");
        assert_eq!(solo.items.len(), 1);
        assert_eq!(fx.rel(&solo, 0), b"alpha.txt");
    }
    #[test] // Zig 109-121
    fn atom_cap() {
        let fx = Fixture::new(&["a1 b2 c3 d4 e5 f6 g7 h8.txt", "zzz.txt"]);
        let e = fx.engine(false);
        let eight = e.query(b"a1 b2 c3 d4 e5 f6 g7 h8");
        let nine = e.query(b"a1 b2 c3 d4 e5 f6 g7 h8 qqq");
        assert_eq!(eight.items.len(), 1);
        assert_eq!(eight.items.len(), nine.items.len());
        assert_eq!(eight.items[0].score, nine.items[0].score);
    }
    #[test] // Zig 123-139
    fn ranking_exact_basename_and_readme() {
        let fx = Fixture::new(&[
            "foo",
            "foo.txt",
            "README.md",
            "some/deep/path/readme-notes-old.txt",
        ]);
        let e = fx.engine(false);
        let r = e.query(b"foo");
        assert_eq!(fx.rel(&r, 0), b"foo");
        assert!(r.items[0].score >= 900);
        assert_ne!(r.items[0].flags & 1, 0);
        let r = e.query(b"readme");
        assert!(
            fx.pos(&r, "README.md").unwrap()
                < fx.pos(&r, "some/deep/path/readme-notes-old.txt").unwrap()
        );
    }
    #[test] // Zig 141-181
    fn ignore_hidden_packages() {
        let fx = Fixture::new(&[
            "node_modules/x.js",
            ".git/HEAD",
            ".hidden.txt",
            "visible.txt",
            "Foo.app/Contents/Info.plist",
            "Pods/p.m",
            "__pycache__/m.pyc",
        ]);
        {
            let e = fx.engine(false);
            for (q, p) in [
                ("js", "node_modules/x.js"),
                ("head", ".git/HEAD"),
                ("hidden", ".hidden.txt"),
                ("plist", "Foo.app/Contents/Info.plist"),
            ] {
                fx.matches(&e, q, &[], &[p]);
            }
            let r = e.query(b"foo");
            assert_eq!(
                r.items[fx.pos(&r, "Foo.app").unwrap()].kind,
                findit_core::index::Kind::Package as u32
            );
            assert!(e.query(b"pyc").items.is_empty());
        }
        let e = fx.engine(true);
        let r = fx.matches(&e, "hidden", &[".hidden.txt"], &[]);
        assert_ne!(
            r.items[fx.pos(&r, ".hidden.txt").unwrap()].file_flags & 1,
            0
        );
        fx.matches(&e, "head", &[], &[".git/HEAD"]);
    }
    #[test] // Zig 183-203
    fn include_exclude_extensions() {
        let fx = Fixture::new(&["keep.txt", "keep.jpg", "skip.bin", "also.swift", "README"]);
        let mut o = fx.options();
        o.include_exts = vec![b"txt".to_vec(), b"jpg".to_vec()];
        o.exclude_exts = vec![b"jpg".to_vec()];
        let e = fx.configured(o);
        fx.matches(&e, "keep", &["keep.txt"], &["keep.jpg"]);
        fx.matches(&e, "skip", &[], &["skip.bin"]);
        fx.matches(&e, "README", &["README"], &[]);
    }
    #[test] // Zig 205-222
    fn exclude_names_paths() {
        let fx = Fixture::new(&["vendor/v.txt", "skipme/s.txt", "keep/k.txt"]);
        let mut o = fx.options();
        o.exclude_names = vec![b"vendor".to_vec()];
        o.exclude_paths = vec![fx.path("skipme")];
        let e = fx.configured(o);
        fx.matches(
            &e,
            "txt",
            &["keep/k.txt"],
            &["vendor/v.txt", "skipme/s.txt"],
        );
    }
    #[test] // Zig 224-247
    fn recents_record_open_file_info() {
        let fx = Fixture::new(&["one.txt", "two.txt", "three.txt"]);
        let e = fx.engine(false);
        let r = e.query(b"");
        assert_eq!(r.items.len(), 3);
        assert!(r.items.iter().all(|h| h.flags & 4 != 0));
        let two = fx.path("two.txt");
        e.record_open(&two).unwrap();
        let r = e.query(b"");
        assert_eq!(r.items.len(), 3);
        assert_eq!(fx.rel(&r, 0), b"two.txt");
        let info = e.file_info(r.items[0].file_id).unwrap();
        assert_eq!(info.path, two);
        assert_eq!(info.kind, findit_core::index::Kind::File);
        assert!(e.file_info(999999).is_none());
    }
    #[test] // Zig 249-270
    fn destroy_during_walk() {
        let fx = Fixture::new(&[]);
        for d in 0..40 {
            for f in 0..50 {
                fx.write(&format!("d{d}/file{f}.txt"), b"");
            }
        }
        Engine::create(fx.options()).unwrap().destroy();
    }
    #[test] // Zig 361-439
    fn filters() {
        let fx = Fixture::new(&[
            "alpha_dir/one.swift",
            "alpha_dir/two.md",
            "beta_dir/three.SWIFT",
            "beta_dir/big.bin",
            "beta_dir/dir.swift/x.txt",
            ".hid.swift",
        ]);
        fx.write("beta_dir/big.bin", &[b'x'; 2048]);
        let t = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_577_836_800);
        File::options()
            .write(true)
            .open(fx.root.join("alpha_dir/two.md"))
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_accessed(t).set_modified(t))
            .unwrap();
        let e = fx.engine(true);
        let r = fx.matches(
            &e,
            "ext:swift",
            &[
                "alpha_dir/one.swift",
                "beta_dir/three.SWIFT",
                "beta_dir/dir.swift",
                ".hid.swift",
            ],
            &["alpha_dir/two.md", "beta_dir/dir.swift/x.txt"],
        );
        assert_eq!(r.filter_error, 0);
        assert_eq!(r.atom_count, 0);
        fx.matches(
            &e,
            "ext:swift,md kind:file",
            &["alpha_dir/one.swift", "alpha_dir/two.md"],
            &["beta_dir/dir.swift"],
        );
        fx.matches(
            &e,
            "ext:swift !is:hidden",
            &["alpha_dir/one.swift"],
            &[".hid.swift"],
        );
        assert_eq!(
            fx.matches(&e, "is:hidden", &[".hid.swift"], &[])
                .items
                .len(),
            1
        );
        assert_eq!(
            fx.matches(&e, "size:>1kb kind:file", &["beta_dir/big.bin"], &[])
                .items
                .len(),
            1
        );
        fx.matches(
            &e,
            "size:0 ext:swift",
            &["alpha_dir/one.swift"],
            &["beta_dir/dir.swift"],
        );
        assert_eq!(
            fx.matches(&e, "dm:<2021-01-01", &["alpha_dir/two.md"], &[])
                .items
                .len(),
            1
        );
        assert!(e.query(b"dm:7d ext:md").items.is_empty());
        assert_eq!(
            fx.matches(&e, "path:alpha_dir swift", &["alpha_dir/one.swift"], &[])
                .items
                .len(),
            1
        );
        fx.matches(
            &e,
            "!path:alpha_dir ext:swift kind:file",
            &["beta_dir/three.SWIFT"],
            &["alpha_dir/one.swift"],
        );
        fx.matches(
            &e,
            "!one swift",
            &["beta_dir/three.SWIFT"],
            &["alpha_dir/one.swift"],
        );
        fx.matches(&e, "kind:dir", &["alpha_dir"], &["alpha_dir/one.swift"]);
    }
    #[test] // Zig 441-471
    fn filter_error_offsets() {
        let fx = Fixture::new(&["foo.txt"]);
        let e = fx.engine(false);
        for (q, offset) in [
            ("foo size:huge", 5),
            ("content:x foo", 1),
            ("foo in:@nope", 5),
            ("kind:file kind:nope dm:soon", 11),
        ] {
            assert_eq!(fx.matches(&e, q, &["foo.txt"], &[]).filter_error, offset);
        }
        let r = e.query(b"kind:file ext:txt foo");
        assert_eq!(r.filter_error, 0);
        assert_eq!(r.atom_count, 1);
    }
    #[test] // Zig 473-518
    fn acronym_atoms() {
        let fx = Fixture::new(&["AuthService.swift", "class.txt", "src/TokenManager.swift"]);
        let e = fx.engine(false);
        let r = e.query(b"as");
        let a = fx.pos(&r, "AuthService.swift").unwrap();
        let c = fx.pos(&r, "class.txt").unwrap();
        assert_ne!(r.items[a].flags & 8, 0);
        assert!(r.items[a].score <= findit_core::score::ACRONYM_SCORE_CAP);
        assert_eq!(r.items[c].flags & 8, 0);
        assert!(c < a);
        assert_eq!(spans(&r, a).len(), 2);
        let r = e.query(b"tm");
        assert_ne!(
            r.items[fx.pos(&r, "src/TokenManager.swift").unwrap()].flags & 8,
            0
        );
        fx.matches(&e, "ass", &["AuthService.swift"], &[]);
        let r = e.query(b"auth service");
        assert_eq!(fx.rel(&r, 0), b"AuthService.swift");
        assert_eq!(r.items[0].flags & 8, 0);
        assert!(e.query(b"q~").items.is_empty());
        let r = e.query(b"xq");
        for (i, h) in r.items.iter().enumerate() {
            assert_eq!(h.flags & 9, 0);
            assert!(!basename(&r, i).windows(2).any(|w| w == b"xq"));
        }
    }
    #[test] // Zig 520-554
    fn spans_match_mask() {
        let fx = Fixture::new(&["src/foo/bar.rs", "other/bar.rs"]);
        let e = fx.engine(false);
        let r = e.query(b"src bar");
        assert_eq!(r.atom_count, 2);
        assert_eq!(fx.rel(&r, 0), b"src/foo/bar.rs");
        assert_eq!(r.items[0].match_mask, 3);
        let mut saw_src = false;
        let mut saw_bar = false;
        for sp in spans(&r, 0) {
            if sp.atom == 0 && sp.field == 2 {
                assert_eq!(span_text(&r, 0, sp), b"src");
                saw_src = true;
            }
            if sp.atom == 1 && sp.field == 0 {
                assert_eq!(span_text(&r, 0, sp), b"bar");
                saw_bar = true;
            }
        }
        assert!(saw_src && saw_bar);
        let r = e.query(b"foo bar");
        let i = fx.pos(&r, "src/foo/bar.rs").unwrap();
        let mut saw = false;
        for sp in spans(&r, i) {
            if sp.atom == 0 && sp.field == 1 {
                assert_eq!(span_text(&r, i, sp), b"foo");
                saw = true;
            }
        }
        assert!(saw);
    }
    #[test] // Zig 556-577
    fn exact_atoms() {
        let fx = Fixture::new(&["draft-notes.md", "drift.md", "notes/draft.txt"]);
        let e = fx.engine(false);
        fx.matches(
            &e,
            "\"draft\"",
            &["draft-notes.md", "notes/draft.txt"],
            &["drift.md"],
        );
        fx.matches(&e, "\"notes\"", &["draft-notes.md"], &["notes/draft.txt"]);
        fx.matches(&e, "!\"draft\" md", &["drift.md"], &["draft-notes.md"]);
    }
    #[test] // Zig 579-592
    fn filters_only_scan() {
        let fx = Fixture::new(&["a.txt", "b.md", "c.txt"]);
        let e = fx.engine(false);
        let r = e.query(b"ext:txt");
        assert_eq!(r.items.len(), 2);
        assert_eq!(r.candidates, 2);
        assert_eq!(
            fx.matches(&e, "!md kind:file", &[], &["b.md"]).items.len(),
            2
        );
    }
    #[test] // Zig 594-649 (641-648 use Rust API rather than C ABI)
    fn scope_bookmarks() {
        let fx = Fixture::new(&["p1/x.txt", "p2/x.txt", "p2/deep/y.txt"]);
        let p1 = fx.path("p1");
        let mut p2 = fx.path("p2");
        p2.push(b'/');
        let mut o = fx.options();
        o.bookmark_names = vec![b"two".to_vec()];
        o.bookmark_paths = vec![p2];
        let e = fx.configured(o);
        crate::search::set_scope(&e, Some(&p1));
        fx.matches(&e, "txt", &["p1/x.txt"], &["p2/x.txt"]);
        assert_eq!(e.query(b"").items.len(), 1);
        crate::search::set_scope(&e, None);
        fx.matches(
            &e,
            "in:@two txt",
            &["p2/x.txt", "p2/deep/y.txt"],
            &["p1/x.txt"],
        );
        assert_eq!(
            fx.matches(&e, "!in:@two txt", &["p1/x.txt"], &[])
                .items
                .len(),
            1
        );
        assert_eq!(
            fx.matches(&e, "in:p2/deep txt", &["p2/deep/y.txt"], &[])
                .items
                .len(),
            1
        );
        crate::search::set_scope(&e, Some(b"/"));
        assert_eq!(e.query(b"txt").items.len(), 3);
        crate::search::set_scope(&e, Some(&p1));
        assert_eq!(e.query(b"txt").items.len(), 1);
        crate::search::set_scope(&e, None);
    }
    #[test]
    fn global_ignore_reload_after_initially_empty_walk() {
        let fx = Fixture::new(&["keep.txt", "skip.log", "global.ignore"]);
        let e = fx.engine(false);
        e.wait_idle();
        fx.matches(&e, "ext:txt", &["keep.txt"], &[]);
        fx.matches(&e, "ext:log", &["skip.log"], &[]);
        for (rules, txt_visible, log_visible) in [
            (b"*.log\n".as_slice(), true, false),
            (b"".as_slice(), true, true),
            (b"*.txt\n".as_slice(), false, true),
        ] {
            fx.write("global.ignore", rules);
            let mut opts = fx.options();
            opts.ignore_file = Some(fx.path("global.ignore"));
            e.reload_config(opts).unwrap();
            e.reindex();
            e.wait_idle();
            let txt = e.query(b"ext:txt");
            let log = e.query(b"ext:log");
            assert_eq!(fx.has(&txt, "keep.txt"), txt_visible);
            assert_eq!(fx.has(&log, "skip.log"), log_visible);
        }
    }
    #[test] // Zig 651-691
    fn finditignore() {
        let fx = Fixture::new(&[
            "build/out.o",
            "src/x.log",
            "src/keep.log",
            "src/main.c",
            "sub/build/y.o",
            "notbuild/z.txt",
            "sub/build.txt",
        ]);
        fx.write(".finditignore", b"# ignore\nbuild/\n*.log\n!keep.log\n");
        {
            let e = fx.engine(false);
            assert!(e.query(b"ext:o").items.is_empty());
            fx.matches(&e, "log", &["src/keep.log"], &["src/x.log"]);
            fx.matches(
                &e,
                "build",
                &["notbuild", "sub/build.txt"],
                &["build", "sub/build"],
            );
            fx.matches(&e, "ext:c", &["src/main.c"], &[]);
        }
        fx.write("global.ignore", b"notbuild/\n");
        let mut o = fx.options();
        o.ignore_file = Some(fx.path("global.ignore"));
        let e = fx.configured(o);
        fx.matches(&e, "txt", &["sub/build.txt"], &["notbuild/z.txt"]);
        fx.matches(&e, "log", &[], &["src/x.log"]);
    }

    #[test]
    fn destroy_stops_and_joins_workers_even_when_shared_is_poisoned() {
        let fx = Fixture::new(&["poison.txt"]);
        let e = Engine::create(fx.options()).unwrap();
        e.wait_idle();
        let victim = Arc::clone(&e);
        let _ = std::thread::spawn(move || {
            let _guard = victim.shared.lock().unwrap();
            panic!("intentional test panic to poison shared");
        })
        .join();
        assert!(e.shared.is_poisoned());
        e.destroy();
        assert!(e.stop.load(Ordering::Acquire));
        assert!(e.walk_thread.lock().unwrap().is_none());
        assert!(e.maint_thread.lock().unwrap().is_none());
    }
}
