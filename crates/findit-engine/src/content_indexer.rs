//! `engine/src/content.zig`, indexer half: the low-priority thread that waits
//! for the walk, scans the index for text bodies, reads them in batches and
//! writes them through `findit_store::content::Store` (and the semantic store).
//! The DB layer (schema, FTS5 match, snippets, redaction) is in `findit-store`.
//!
//! Public contract used by `engine.rs` and `search.rs`:
//! - `ContentIndexer::open(engine, app_support_dir, persist, max_bytes)` spawns the thread.
//! - `ContentIndexer::open_read_only(engine, app_support_dir)` never writes the DB, no thread.
//! - `store()` exposes the DB for `search.rs` (`match_ids`) and snippets.
//! - `files()`, `pending()`, `is_idle()`, `revision()` feed `findit_status_t`.
//! - `request_scan()`, `on_removed(path)`, `on_changed(path)` are the engine hooks.
//! - `close(self: &Arc<Self>)` stops and joins the thread; idempotent.
//! - `coverage()` is the persisted body coverage (see below).
//!
//! Coverage (M2-104): a writer marks the store `Partial` when it opens (the
//! name walk it is about to publish may add files) and whenever a later scan
//! finds work, and `Complete` only once a scan has finished and its queue has
//! drained without a failed batch. A run that is cancelled or killed in
//! between leaves `Partial` on disk, so readers say the content index is
//! incomplete instead of answering silently from part of it; the next run
//! resumes (bodies whose metadata already matches are not read again).
//! Live single-file updates after that do not flip the state.
//!
//! Lock order is engine shared -> queue or store. File reads and PDF callbacks
//! run without those locks. Only the worker owns skip/PDF state; persisted
//! metadata lives in the store's `known` map. Read-only hooks append delta-log
//! lines, never mutate the database, and are idle from the moment of open.

use std::collections::{HashMap, VecDeque};
use std::ffi::OsStr;
use std::fs::{self, File, Metadata};
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use findit_core::ignore::strip_slash;
use findit_core::index::{Index, Kind, path_hash};
use findit_core::score::path_basename;
use findit_store::content::{
    BATCH, BATCH_BYTES, ContentError, Coverage, KnownMeta, PreparedBody, REDACT_LOOKAHEAD,
    SCAN_CHUNK, SNIFF_BYTES, Store, extend_redacted_prefix, fold_body, is_extracted_name,
    is_secret_name, is_text_candidate, is_text_ext, looks_binary, looks_utf8, meta_matches,
    parse_anchored, redact_secrets,
};

use crate::engine::Engine;
use crate::walk;

const FLAG_DATALESS: u8 = 1 << 1;
const SF_DATALESS: u32 = 0x4000_0000;
#[cfg(target_os = "macos")]
const MAX_PATH_BYTES: usize = 1024;
#[cfg(not(target_os = "macos"))]
const MAX_PATH_BYTES: usize = 4096;

/// App-side PDF extraction request sink. Configure before opening the indexer.
pub type PdfEmitFn = fn(&[u8]);
static PDF_EMIT: Mutex<Option<PdfEmitFn>> = Mutex::new(None);

/// Installs the helper's `PDF <path>\n` sink; PDF bytes are never read here.
pub fn set_pdf_emitter(emitter: Option<PdfEmitFn>) {
    *PDF_EMIT.lock().unwrap() = emitter;
}

#[derive(Default)]
struct BodyScope {
    roots: Option<Vec<Vec<u8>>>,
    exclude: Vec<Vec<u8>>,
}

static BODY_SCOPE: LazyLock<RwLock<BodyScope>> =
    LazyLock::new(|| RwLock::new(BodyScope::default()));
static INITIAL_ON_BATTERY: AtomicBool = AtomicBool::new(false);

/// Sets initial battery-power throttling before opening the indexer.
pub fn set_initial_on_battery(on_battery: bool) {
    INITIAL_ON_BATTERY.store(on_battery, Ordering::Release);
}

/// Sets body-only policy before opening the indexer. `None` includes all name
/// index roots; `Some([])` includes none. This never changes name search.
pub fn set_body_scope(roots: Option<Vec<Vec<u8>>>, exclude: Vec<Vec<u8>>) {
    *BODY_SCOPE.write().unwrap() = BodyScope { roots, exclude };
}

fn path_is_under(path: &[u8], root: &[u8]) -> bool {
    !root.is_empty()
        && path.starts_with(root)
        && (path.len() == root.len() || root.ends_with(b"/") || path[root.len()] == b'/')
}

impl BodyScope {
    fn skips(&self, path: &[u8]) -> bool {
        if let Some(roots) = &self.roots
            && !roots.iter().any(|root| path_is_under(path, root))
        {
            return true;
        }
        self.exclude.iter().any(|root| path_is_under(path, root))
    }
}

fn default_body_skipped(path: &[u8]) -> bool {
    let mut prev_claude = false;
    for part in path.split(|&b| b == b'/') {
        if part.is_empty() {
            continue;
        }
        if prev_claude && part == b"worktrees" {
            return true;
        }
        prev_claude = part == b".claude";
        for suffix in [
            b".photoslibrary".as_slice(),
            b".musiclibrary",
            b".aplibrary",
        ] {
            if part.len() > suffix.len()
                && part[part.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
            {
                return true;
            }
        }
    }
    false
}

fn body_skipped(path: &[u8]) -> bool {
    default_body_skipped(path) || BODY_SCOPE.read().unwrap().skips(path)
}

enum Item {
    Index(u32),
    Forget(Vec<u8>),
    Path(Vec<u8>),
    Supplied(Supplied),
}

struct Supplied {
    path: Vec<u8>,
    meta: KnownMeta,
    body: Vec<u8>,
    skip: bool,
}

#[derive(Default)]
struct WorkerState {
    skipped: HashMap<u64, KnownMeta>,
    pdf_pending: HashMap<u64, KnownMeta>,
}

struct Resolved {
    id: u32,
    path: Vec<u8>,
    meta: KnownMeta,
    sniff_utf8: bool,
    needs_vector: bool,
}

struct Body {
    path: Vec<u8>,
    off: usize,
    len: usize,
    meta: KnownMeta,
    existed: bool,
    file_id: u32,
    /// Redacted, unfolded extracted text `(off, len)` in the batch and its
    /// anchor header JSON (M2-044 shared snippets).
    extracted: Option<(usize, usize, String)>,
}

#[derive(Default)]
struct Batch {
    forgets: Vec<Vec<u8>>,
    bodies: Vec<Body>,
    bytes: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReadOutcome {
    Ok,
    Skip,
    Dataless,
}

pub struct ContentIndexer {
    pub store: Store,
    pub engine: Mutex<Option<Arc<Engine>>>,
    pub in_memory: bool,
    pub read_only: bool,
    pub max_bytes: u64,
    pub stop: AtomicBool,
    pub scan_requested: AtomicBool,
    pub on_battery: AtomicBool,
    force_scan: AtomicBool,
    pub active: AtomicBool,
    pub pending: AtomicU32,
    pub files: AtomicU32,
    pub revision: AtomicU64,
    pub bodies_indexed: AtomicU64,
    pub bytes_indexed: AtomicU64,
    pub bodies_skipped: AtomicU64,
    pub index_ns: AtomicU64,
    pub scans: AtomicU32,
    /// Full background posting audits attempted by this writer.
    pub posting_audits: AtomicU32,
    pub thread: Mutex<Option<JoinHandle<()>>>,
    /// Snapshot remapping clears pending PDF requests on the next scan.
    pub pdf_clear: AtomicBool,
    /// SQLite reported the database damaged (M2-104 bug 2). Readers warn;
    /// the writer engine discards and rebuilds the store on its next tick.
    pub corrupt: AtomicBool,
    /// Writer only: the database file to verify once before the first scan.
    verify: Mutex<Option<PathBuf>>,
    // Empty, content-free request shared by the app reader and the helper.
    // Snapshot CLI reads never create a file.
    repair_marker: Option<PathBuf>,
    repair_requested: AtomicBool,
    undelivered_epoch: Mutex<Option<u64>>,
    /// The owning engine runs a maintain tick that replaces a damaged store,
    /// so idleness waits for it (the helper rebuilds on its next SCAN).
    rebuilds_on_tick: AtomicBool,
    /// Writer: the persisted coverage is `Complete` (avoids redundant writes).
    coverage_complete: AtomicBool,
    /// Writer: a scan finished; `Complete` once its queue drains.
    scan_finished: AtomicBool,
    /// Writer: a batch or prune failed since the last scan started.
    failed_since_scan: AtomicBool,
    queue: Mutex<VecDeque<Item>>,
    queue_ready: Condvar,
}

impl ContentIndexer {
    fn new(engine: Arc<Engine>, store: Store, repair_marker: Option<PathBuf>) -> Arc<Self> {
        let files = store.file_count();
        Arc::new(Self {
            in_memory: store.in_memory,
            read_only: store.read_only,
            max_bytes: store.max_bytes,
            scan_requested: AtomicBool::new(!store.read_only),
            on_battery: AtomicBool::new(INITIAL_ON_BATTERY.load(Ordering::Acquire)),
            force_scan: AtomicBool::new(false),
            store,
            engine: Mutex::new(Some(engine)),
            stop: AtomicBool::new(false),
            active: AtomicBool::new(false),
            pending: AtomicU32::new(0),
            files: AtomicU32::new(files),
            revision: AtomicU64::new(0),
            bodies_indexed: AtomicU64::new(0),
            bytes_indexed: AtomicU64::new(0),
            bodies_skipped: AtomicU64::new(0),
            index_ns: AtomicU64::new(0),
            scans: AtomicU32::new(0),
            posting_audits: AtomicU32::new(0),
            thread: Mutex::new(None),
            pdf_clear: AtomicBool::new(false),
            corrupt: AtomicBool::new(false),
            verify: Mutex::new(None),
            repair_marker,
            repair_requested: AtomicBool::new(false),
            undelivered_epoch: Mutex::new(None),
            rebuilds_on_tick: AtomicBool::new(false),
            coverage_complete: AtomicBool::new(false),
            scan_finished: AtomicBool::new(false),
            failed_since_scan: AtomicBool::new(false),
            queue: Mutex::new(VecDeque::new()),
            queue_ready: Condvar::new(),
        })
    }

    pub fn open(
        engine: Arc<Engine>,
        app_support_dir: Option<&Path>,
        persist: bool,
        max_bytes: u64,
    ) -> Result<Arc<Self>, ContentError> {
        let store = Store::open(app_support_dir, persist, max_bytes)?;
        if persist
            && store.in_memory
            && let Some(dir) = app_support_dir
        {
            crate::log_warn!(
                "content: cannot open {}/index/{}; using in-memory index",
                dir.display(),
                findit_store::content::DB_NAME,
            );
        }
        let in_memory = store.in_memory;
        // Before the walk publishes names this store may not cover yet.
        if let Err(error) = store.set_coverage(Coverage::Partial) {
            crate::log_warn!("content: cannot record coverage: {error:?}");
        }
        let marker = app_support_dir
            .filter(|_| !in_memory)
            .map(Self::marker_path);
        let indexer = Self::new(Arc::clone(&engine), store, marker);
        indexer.rebuilds_on_tick.store(
            !engine.read_only && !engine.external_content,
            Ordering::Release,
        );
        if persist
            && !in_memory
            && let Some(dir) = app_support_dir
        {
            // Show Repairing to external readers as soon as the helper opens
            // a pre-migration store, including while the name walk completes.
            if !matches!(indexer.store.posting_audit_current(), Ok(true)) {
                indexer.request_posting_repair();
            } else if engine.verify_content_pages {
                // An explicit CLI index operation retains its structural check.
                *indexer.verify.lock().unwrap() =
                    Some(dir.join("index").join(findit_store::content::DB_NAME));
            }
        }
        let worker = Arc::clone(&indexer);
        let handle = thread::Builder::new()
            .stack_size(4 << 20)
            .spawn(move || worker.run(&engine))?;
        *indexer.thread.lock().unwrap() = Some(handle);
        Ok(indexer)
    }

    /// A reader of another writer's store: `Snapshot` for a one-shot engine
    /// (L-01), `Shared` for a long-lived one (rfrust H1).
    pub fn open_read_only(
        engine: Arc<Engine>,
        app_support_dir: &Path,
        mode: findit_store::ro::Mode,
    ) -> Result<Arc<Self>, ContentError> {
        Ok(Self::new(
            engine,
            Store::open_read_only_mode(app_support_dir, mode)?,
            (mode == findit_store::ro::Mode::Shared).then(|| Self::marker_path(app_support_dir)),
        ))
    }

    fn marker_path(support: &Path) -> PathBuf {
        support.join("index").join("content-repair.request")
    }

    pub fn is_repairing(&self) -> bool {
        if self.repair_requested.load(Ordering::Acquire)
            || self.repair_marker.as_ref().is_some_and(|p| p.exists())
        {
            return true;
        }
        let mut pending = self.undelivered_epoch.lock().unwrap();
        // The helper might have fixed the store during its own startup
        // audit even while this reader could not write the request.
        if pending.is_some_and(|epoch| self.store.posting_repair_epoch() != epoch) {
            *pending = None;
        }
        pending.is_some()
    }

    fn request_posting_repair(&self) {
        if !self.read_only || self.repair_marker.is_none() {
            self.repair_requested.store(true, Ordering::Release);
        }
        if let Some(marker) = &self.repair_marker {
            // create_new never follows a pre-existing link or truncates a file.
            let mut pending = self.undelivered_epoch.lock().unwrap();
            match File::create_new(marker) {
                Ok(_) => *pending = None,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => *pending = None,
                Err(e) if pending.is_none() => {
                    crate::log_warn!("content: could not signal posting repair: {}", e.kind());
                    if self.read_only {
                        *pending = Some(self.store.posting_repair_epoch());
                    }
                }
                Err(_) => {}
            }
        }
        self.queue_ready.notify_one();
    }

    pub(crate) fn match_ids(
        &self,
        index: &Index,
        terms: &[&[u8]],
        all: bool,
        limit: usize,
        mut pred: impl FnMut(u32) -> bool,
        cancel: crate::search::Cancellation<'_>,
    ) -> Result<Vec<u32>, ContentError> {
        let cancelled = || cancel.is_canceled();
        let tried_ranked = !self.is_repairing();
        if !tried_ranked && self.undelivered_epoch.lock().unwrap().is_some() {
            self.request_posting_repair();
        }
        if tried_ranked {
            match self.store.match_ids_ordered(
                index,
                terms,
                all,
                limit,
                &mut pred,
                cancelled,
                true,
                cancel.sqlite_progress(),
            ) {
                Err(ContentError::Sqlite(e)) if findit_store::health::is_corruption(&e) => {}
                other => return other,
            }
        }
        let hits = self.store.match_ids_ordered(
            index,
            terms,
            all,
            limit,
            pred,
            cancelled,
            false,
            cancel.sqlite_progress(),
        )?;
        if tried_ranked && !cancelled() && !self.is_repairing() {
            self.request_posting_repair();
        }
        Ok(hits)
    }

    /// Only the writer repairs. Keep serving unranked results on a transient
    /// error and retry with backoff. A logical FTS error never authorizes discard.
    fn check_postings(&self) -> bool {
        if let Some(marker) = &self.repair_marker
            && self.is_repairing()
            && let Some(dir) = marker.parent()
            && matches!(
                findit_store::health::deep_check(&dir.join(findit_store::content::DB_NAME)),
                findit_store::health::DbHealth::Corrupt(_)
            )
        {
            self.corrupt.store(true, Ordering::Release);
            return false;
        }
        self.posting_audits.fetch_add(1, Ordering::Relaxed);
        match self
            .store
            .repair_orphan_postings(|| self.request_posting_repair())
        {
            Ok(n) => {
                if let Some(marker) = &self.repair_marker
                    && let Err(e) = fs::remove_file(marker)
                    && e.kind() != std::io::ErrorKind::NotFound
                {
                    crate::log_warn!("content: could not clear repair request: {}", e.kind());
                    return false;
                }
                self.repair_requested.store(false, Ordering::Release);
                if n > 0 {
                    crate::log_warn!("content: repaired postings for {n} document(s)");
                    self.revision.fetch_add(1, Ordering::AcqRel);
                    self.request_scan();
                }
                true
            }
            Err(e) => {
                crate::log_warn!("content: background posting check failed: {e:?}");
                self.request_posting_repair();
                false
            }
        }
    }

    /// Records SQLite corruption reported by `error` (any other error is
    /// left to the caller). Returns whether it was corruption.
    pub fn note_error(&self, error: &ContentError) -> bool {
        let corrupt =
            matches!(error, ContentError::Sqlite(e) if findit_store::health::is_corruption(e));
        if corrupt {
            // Only a failed structural check can authorize a writer discard.
            // The background worker also handles on-demand requests from readers.
            if self.read_only {
                self.corrupt.store(true, Ordering::Release);
            }
            self.request_posting_repair();
        }
        corrupt
    }

    pub fn is_corrupt(&self) -> bool {
        self.corrupt.load(Ordering::Acquire)
    }

    /// Persisted body coverage; `None` for a store from an older writer
    /// (treated as complete).
    pub fn coverage(&self) -> Option<Coverage> {
        self.store.coverage()
    }

    /// Writer: records `Partial` unless it already is.
    fn mark_partial(&self) {
        if self.coverage_complete.swap(false, Ordering::AcqRel)
            && let Err(error) = self.store.set_coverage(Coverage::Partial)
        {
            crate::log_warn!("content: cannot record coverage: {error:?}");
        }
    }

    /// Writer: after a finished scan has drained, records `Complete`.
    fn mark_complete_if_drained(&self) {
        if self.stop.load(Ordering::Acquire)
            || self.scan_requested.load(Ordering::Acquire)
            || !self.scan_finished.swap(false, Ordering::AcqRel)
        {
            return;
        }
        if self.failed_since_scan.load(Ordering::Acquire) {
            crate::log_warn!("content: a batch failed; coverage stays partial until the next scan");
            return;
        }
        match self.store.set_coverage(Coverage::Complete) {
            Ok(()) => self.coverage_complete.store(true, Ordering::Release),
            Err(error) => crate::log_warn!("content: cannot record coverage: {error:?}"),
        }
    }

    #[inline]
    pub fn store(&self) -> &Store {
        &self.store
    }

    pub fn files(&self) -> u32 {
        self.files.load(Ordering::Acquire)
    }

    pub fn pending(&self) -> u32 {
        self.pending.load(Ordering::Acquire)
    }

    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    #[inline]
    fn runnable_scan_pending(&self) -> bool {
        self.scan_requested.load(Ordering::Acquire)
            && (!self.on_battery.load(Ordering::Acquire)
                || self.force_scan.load(Ordering::Acquire))
    }

    /// `isIdle`: no runnable scan requested, not active, queue empty.
    pub fn is_idle(&self) -> bool {
        // A damaged writer store is not idle until the engine replaces it.
        !(self.corrupt.load(Ordering::Acquire) && self.rebuilds_on_tick.load(Ordering::Acquire))
            && !self.runnable_scan_pending()
            && !self.active.load(Ordering::Acquire)
            && self.pending() == 0
    }

    pub fn request_scan(&self) {
        if self.read_only {
            return;
        }
        self.scan_requested.store(true, Ordering::Release);
        let _queue = self.queue.lock().unwrap();
        self.queue_ready.notify_one();
    }

    pub fn request_forced_scan(&self) {
        if self.read_only {
            return;
        }
        self.force_scan.store(true, Ordering::Release);
        self.request_scan();
    }

    pub fn set_on_battery(&self, on_battery: bool) {
        let was = self.on_battery.swap(on_battery, Ordering::AcqRel);
        if was && !on_battery && !self.read_only {
            self.scan_requested.store(true, Ordering::Release);
            let _queue = self.queue.lock().unwrap();
            self.queue_ready.notify_one();
        }
    }

    pub fn on_removed(&self, path: &[u8]) {
        if self.read_only {
            self.append_delta(b'-', path);
            return;
        }
        let path = strip_slash(path);
        if !path.is_empty() {
            self.push(Item::Forget(path.to_vec()));
        }
    }

    pub fn on_changed(&self, path: &[u8]) {
        if self.read_only {
            self.append_delta(b'+', path);
        } else {
            self.enqueue_path(path);
        }
    }

    fn append_delta(&self, op: u8, path: &[u8]) {
        if strip_slash(path).len() <= MAX_PATH_BYTES {
            self.store.append_delta_log(op, path);
        }
    }

    /// Queues an indexed record; safe while the engine's shared mutex is held.
    pub fn enqueue(&self, id: u32) {
        if id != 0 && !self.read_only {
            self.push(Item::Index(id));
        }
    }

    /// Queues a live path, using fresh stat metadata rather than snapshot metadata.
    pub fn enqueue_path(&self, path: &[u8]) {
        if !self.read_only
            && let Some(path) = queue_path(path)
        {
            self.push(Item::Path(path.to_vec()));
        }
    }

    /// Accepts the app's extracted text layer, applying the normal cap and redaction.
    pub fn enqueue_text(&self, path: &[u8], mtime_ns: i64, size: u64, body: &[u8]) {
        if !self.read_only
            && let Some(path) = queue_path(path)
        {
            self.push(Item::Supplied(Supplied {
                path: path.to_vec(),
                meta: KnownMeta { mtime_ns, size },
                body: body.to_vec(),
                skip: false,
            }));
        }
    }

    /// Remembers a failed/empty PDF extract until its metadata changes.
    pub fn enqueue_skip(&self, path: &[u8], mtime_ns: i64, size: u64) {
        if !self.read_only
            && let Some(path) = queue_path(path)
        {
            self.push(Item::Supplied(Supplied {
                path: path.to_vec(),
                meta: KnownMeta { mtime_ns, size },
                body: Vec::new(),
                skip: true,
            }));
        }
    }

    pub fn wait_idle(&self) {
        while !self.is_idle() && !self.stop.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(2));
        }
    }

    pub fn close(self: &Arc<Self>) {
        self.stop.store(true, Ordering::Release);
        {
            let _queue = self.queue.lock().unwrap();
            self.queue_ready.notify_all();
        }
        // Keep the join guard until completion: concurrent close callers must
        // not return while another caller is still joining this worker.
        let mut handle = self.thread.lock().unwrap();
        if let Some(thread) = handle.take() {
            let _ = thread.join();
        }
        self.queue.lock().unwrap().clear();
        self.engine.lock().unwrap().take();
    }

    fn push(&self, item: Item) {
        let mut queue = self.queue.lock().unwrap();
        queue.push_back(item);
        self.pending.fetch_add(1, Ordering::AcqRel);
        self.queue_ready.notify_one();
    }

    fn run(&self, engine: &Engine) {
        findit_sys::thread::set_background_qos();
        findit_sys::thread::throttle_io();
        let mut state = WorkerState::default();
        let mut items = Vec::with_capacity(BATCH);
        let mut next_repair = Instant::now();
        while !self.stop.load(Ordering::Acquire) {
            if self.runnable_scan_pending() {
                if !engine.is_done()
                    || engine.walk_active.load(Ordering::Acquire) != 0
                    || engine.live_active.load(Ordering::Acquire) != 0
                    || engine.reindex_requested.load(Ordering::Acquire)
                {
                    thread::sleep(Duration::from_millis(50));
                    continue;
                }
                self.active.store(true, Ordering::Release);
                self.scan_requested.store(false, Ordering::Release);
                self.force_scan.store(false, Ordering::Release);
                // Explicit offline indexing can also verify physical SQLite pages.
                let verify = self.verify.lock().unwrap().take();
                if let Some(ref db) = verify
                    && let findit_store::health::DbHealth::Corrupt(reason) =
                        findit_store::health::deep_check(db)
                {
                    crate::log_warn!(
                        "content: {} failed its integrity check: {reason}",
                        db.display()
                    );
                    self.corrupt.store(true, Ordering::Release);
                    self.active.store(false, Ordering::Release);
                    continue;
                }
                if self.is_repairing() && Instant::now() >= next_repair && !self.check_postings() {
                    next_repair = Instant::now() + Duration::from_secs(60);
                }
                self.failed_since_scan.store(false, Ordering::Release);
                self.scan(engine, &mut state);
                if !self.stop.load(Ordering::Acquire) {
                    if self.pending() > 0 {
                        self.mark_partial();
                    }
                    self.scan_finished.store(true, Ordering::Release);
                }
                self.checkpoint_if_idle(engine);
                self.active.store(false, Ordering::Release);
                continue;
            }
            if self.is_repairing() && Instant::now() >= next_repair {
                self.active.store(true, Ordering::Release);
                if !self.check_postings() {
                    next_repair = Instant::now() + Duration::from_secs(60);
                }
                self.active.store(false, Ordering::Release);
            }
            {
                let mut queue = self.queue.lock().unwrap();
                while queue.is_empty()
                    && !self.stop.load(Ordering::Acquire)
                    && !self.runnable_scan_pending()
                    && !(Instant::now() >= next_repair && self.is_repairing())
                {
                    queue = self
                        .queue_ready
                        .wait_timeout(queue, Duration::from_millis(250))
                        .unwrap()
                        .0;
                }
                if queue.is_empty() {
                    continue;
                }
                self.active.store(true, Ordering::Release);
                let count = queue.len().min(BATCH);
                items.extend(queue.drain(..count));
                self.pending.fetch_sub(count as u32, Ordering::AcqRel);
            }
            if let Err(error) = self.process(engine, &mut state, &mut items) {
                self.note_error(&error);
                self.failed_since_scan.store(true, Ordering::Release);
                crate::log_warn!("content: batch failed: {error:?}");
            }
            items.clear();
            self.checkpoint_if_idle(engine);
            self.active.store(false, Ordering::Release);
        }
    }

    fn checkpoint_if_idle(&self, engine: &Engine) {
        if !self.queue.lock().unwrap().is_empty() || self.runnable_scan_pending() {
            return;
        }
        self.mark_complete_if_drained();
        // Clone handles before taking store locks; never invert store/engine order.
        let semantic = engine.shared.lock().unwrap().semantic.clone();
        if let Err(error) = self.store.checkpoint_idle() {
            crate::log_warn!("content: idle checkpoint failed: {error:?}");
        }
        if let Some(semantic) = semantic
            && let Err(error) = semantic.checkpoint_idle()
        {
            crate::log_warn!("semantic: idle checkpoint failed: {error:?}");
        }
    }

    fn known(&self, hash: u64) -> Option<KnownMeta> {
        self.store.known.lock().unwrap().get(&hash).copied()
    }

    fn scan(&self, engine: &Engine, state: &mut WorkerState) {
        if self.pdf_clear.swap(false, Ordering::AcqRel) {
            state.pdf_pending.clear();
        }
        if let Err(error) = self.prune_stale(engine) {
            self.failed_since_scan.store(true, Ordering::Release);
            crate::log_warn!("content: prune failed: {error:?}");
        }
        let mut id = 1u32;
        let mut queued = 0u32;
        let mut path_buf = [0u8; MAX_PATH_BYTES];
        let mut pdfs = Vec::new();
        while !self.stop.load(Ordering::Acquire) {
            {
                let mut shared = engine.shared.lock().unwrap();
                let count = shared.index.count();
                if id > count {
                    break;
                }
                let end = count.min(id.saturating_add(SCAN_CHUNK - 1));
                for next in id..=end {
                    if next != id && (next - id).is_multiple_of(512) {
                        shared = engine.yield_to_search(shared);
                    }
                    let Some(record) = shared.index.get(next) else {
                        continue;
                    };
                    if record.kind != Kind::File || record.flags & FLAG_DATALESS != 0 {
                        continue;
                    }
                    let name = shared.index.name_of(next);
                    let Ok(path) = shared.index.write_path(next, &mut path_buf) else {
                        continue;
                    };
                    let hash = path_hash(path);
                    let known = self.known(hash);
                    if is_secret_name(name) || is_secret_name(path) || body_skipped(path) {
                        if known.is_some() {
                            self.on_removed(path);
                        }
                        continue;
                    }
                    let meta = KnownMeta {
                        mtime_ns: record.mtime_ns,
                        size: record.size,
                    };
                    if same_meta(state.skipped.get(&hash).copied(), meta) {
                        continue;
                    }
                    if is_extracted_name(name) {
                        if same_meta(known, meta)
                            || same_meta(state.pdf_pending.get(&hash).copied(), meta)
                        {
                            continue;
                        }
                        state.pdf_pending.insert(hash, meta);
                        pdfs.push(path.to_vec());
                        continue;
                    }
                    if !is_text_candidate(name) {
                        continue;
                    }
                    if same_meta(known, meta)
                        && shared
                            .semantic
                            .as_ref()
                            .is_none_or(|sem| sem.contains(hash))
                    {
                        continue;
                    }
                    self.enqueue(next);
                    queued += 1;
                }
                id = end.saturating_add(1);
            }
            for path in pdfs.drain(..) {
                emit_pdf_line(&path);
            }
        }
        self.scans.fetch_add(1, Ordering::Relaxed);
        if queued > 0 {
            crate::log_info!("content: scan queued {queued} bodies");
        }
    }

    fn prune_stale(&self, engine: &Engine) -> Result<(), ContentError> {
        let mut after = 0;
        while !self.stop.load(Ordering::Acquire) {
            let shared = engine.shared.lock().unwrap();
            let paths = self.store.meta_paths_after(after)?;
            for (rowid, path) in &paths {
                after = *rowid;
                let record = shared
                    .index
                    .lookup_path(path)
                    .and_then(|id| shared.index.get(id));
                if record.is_none_or(|r| r.kind != Kind::File || r.flags & FLAG_DATALESS != 0)
                    || is_secret_name(path)
                    || body_skipped(path)
                    || !walk::should_index_path_kind_locked(engine, &shared, path, false)
                {
                    self.on_removed(path);
                }
            }
            // Prune batches are only 64 rows, already below the 512-id cap.
            // Step aside before reacquiring for the next batch as well.
            drop(engine.yield_to_search(shared));
            if paths.len() < BATCH {
                break;
            }
        }
        Ok(())
    }

    fn process(
        &self,
        engine: &Engine,
        state: &mut WorkerState,
        items: &mut Vec<Item>,
    ) -> Result<(), ContentError> {
        let started = Instant::now();
        let mut batch = Batch::default();
        let mut todo = Vec::new();
        let mut paths = Vec::new();
        let mut supplied = Vec::new();
        {
            let shared = engine.shared.lock().unwrap();
            let mut path_buf = [0u8; MAX_PATH_BYTES];
            for item in items.drain(..) {
                match item {
                    Item::Forget(path) => batch.forgets.push(path),
                    Item::Path(path) => paths.push(path),
                    Item::Supplied(body) => supplied.push(body),
                    Item::Index(id) => {
                        let Some(record) = shared.index.get(id) else {
                            continue;
                        };
                        if record.kind != Kind::File || record.flags & FLAG_DATALESS != 0 {
                            continue;
                        }
                        let name = shared.index.name_of(id);
                        let Ok(path) = shared.index.write_path(id, &mut path_buf) else {
                            continue;
                        };
                        let hash = path_hash(path);
                        if is_secret_name(name) || is_secret_name(path) || body_skipped(path) {
                            if self.known(hash).is_some() {
                                batch.forgets.push(path.to_vec());
                            }
                            continue;
                        }
                        let meta = KnownMeta {
                            mtime_ns: record.mtime_ns,
                            size: record.size,
                        };
                        if same_meta(state.skipped.get(&hash).copied(), meta) {
                            continue;
                        }
                        if !walk::should_index_path_kind_locked(engine, &shared, path, false) {
                            batch.forgets.push(path.to_vec());
                            continue;
                        }
                        if is_extracted_name(name) {
                            paths.push(path.to_vec());
                            continue;
                        }
                        if !is_text_candidate(name) {
                            continue;
                        }
                        todo.push(Resolved {
                            id,
                            path: path.to_vec(),
                            meta,
                            sniff_utf8: !is_text_ext(name),
                            needs_vector: shared
                                .semantic
                                .as_ref()
                                .is_some_and(|sem| !sem.contains(hash)),
                        });
                    }
                }
            }
        }
        let mut skipped = 0;
        for path in paths {
            self.stage_path(engine, state, path, &mut batch, &mut skipped)?;
        }
        for body in supplied {
            self.stage_supplied(engine, state, body, &mut batch)?;
        }
        for item in todo {
            let hash = path_hash(&item.path);
            let known = self.known(hash);
            if (same_meta(known, item.meta) && !item.needs_vector)
                || same_meta(state.skipped.get(&hash).copied(), item.meta)
            {
                continue;
            }
            let off = batch.bytes.len();
            let outcome = read_body(
                &item.path,
                self.max_bytes,
                &mut batch.bytes,
                item.sniff_utf8,
            );
            match outcome {
                ReadOutcome::Ok => batch.bodies.push(Body {
                    path: item.path,
                    off,
                    len: batch.bytes.len() - off,
                    meta: item.meta,
                    existed: known.is_some(),
                    file_id: item.id,
                    extracted: None,
                }),
                ReadOutcome::Dataless | ReadOutcome::Skip => {
                    batch.bytes.truncate(off);
                    state.skipped.insert(hash, item.meta);
                    skipped += 1;
                    if known.is_some() {
                        batch.forgets.push(item.path);
                    }
                }
            }
            if batch.bytes.len() >= BATCH_BYTES {
                self.commit_batch(engine, state, &mut batch)?;
            }
        }
        if !batch.forgets.is_empty() || !batch.bodies.is_empty() {
            self.commit_batch(engine, state, &mut batch)?;
        }
        self.bodies_skipped.fetch_add(skipped, Ordering::Relaxed);
        self.index_ns
            .fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
        Ok(())
    }

    fn stage_path(
        &self,
        engine: &Engine,
        state: &mut WorkerState,
        path: Vec<u8>,
        batch: &mut Batch,
        skipped: &mut u64,
    ) -> Result<(), ContentError> {
        let allowed = walk::should_index_path_kind(engine, &path, false);
        let hash = path_hash(&path);
        let known = self.known(hash);
        if !allowed || is_secret_name(&path) || body_skipped(&path) {
            if !allowed || known.is_some() {
                batch.forgets.push(path);
            }
            return Ok(());
        }
        let Some(st) = stat_follow(&path) else {
            batch.forgets.push(path);
            return Ok(());
        };
        if !st.is_file() {
            batch.forgets.push(path);
            return Ok(());
        }
        let meta = metadata_key(&st);
        if metadata_flags(&st) & SF_DATALESS != 0 {
            state.skipped.insert(hash, meta);
            *skipped += 1;
            if known.is_some() {
                batch.forgets.push(path);
            }
            return Ok(());
        }
        if is_extracted_name(&path) {
            if !same_meta(known, meta) && !same_meta(state.pdf_pending.get(&hash).copied(), meta) {
                state.pdf_pending.insert(hash, meta);
                emit_pdf_line(&path);
            }
            return Ok(());
        }
        let name = path_basename(&path);
        if !is_text_candidate(name) {
            if known.is_some() {
                batch.forgets.push(path);
            }
            return Ok(());
        }
        if same_meta(state.skipped.get(&hash).copied(), meta) {
            return Ok(());
        }
        let needs_vector = engine
            .shared
            .lock()
            .unwrap()
            .semantic
            .as_ref()
            .is_some_and(|sem| !sem.contains(hash));
        if same_meta(known, meta) && !needs_vector {
            return Ok(());
        }
        let off = batch.bytes.len();
        let outcome = read_body(&path, self.max_bytes, &mut batch.bytes, !is_text_ext(name));
        match outcome {
            ReadOutcome::Ok => {
                let file_id = engine
                    .shared
                    .lock()
                    .unwrap()
                    .index
                    .lookup_path(&path)
                    .unwrap_or(0);
                batch.bodies.push(Body {
                    path,
                    off,
                    len: batch.bytes.len() - off,
                    meta,
                    existed: known.is_some(),
                    file_id,
                    extracted: None,
                });
            }
            ReadOutcome::Dataless | ReadOutcome::Skip => {
                batch.bytes.truncate(off);
                state.skipped.insert(hash, meta);
                *skipped += 1;
                if known.is_some() {
                    batch.forgets.push(path);
                }
            }
        }
        if batch.bytes.len() >= BATCH_BYTES {
            self.commit_batch(engine, state, batch)?;
        }
        Ok(())
    }

    fn stage_supplied(
        &self,
        engine: &Engine,
        state: &mut WorkerState,
        supplied: Supplied,
        batch: &mut Batch,
    ) -> Result<(), ContentError> {
        let hash = path_hash(&supplied.path);
        if is_secret_name(&supplied.path) || body_skipped(&supplied.path) {
            batch.forgets.push(supplied.path);
            state.pdf_pending.remove(&hash);
            return Ok(());
        }
        if supplied.skip
            || supplied
                .body
                .iter()
                .all(|b| matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
        {
            state.skipped.insert(hash, supplied.meta);
            state.pdf_pending.remove(&hash);
            if self.known(hash).is_some() {
                batch.forgets.push(supplied.path);
            }
            return Ok(());
        }
        // M2-044: an anchored payload keeps a redacted, unfolded copy plus its
        // anchors so every client reads the same passages and locations.
        let (plain, header) = match parse_anchored(&supplied.body) {
            Some((header, text)) => (text, header),
            None => (supplied.body.as_slice(), None),
        };
        if plain
            .iter()
            .all(|b| matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
        {
            state.skipped.insert(hash, supplied.meta);
            state.pdf_pending.remove(&hash);
            if self.known(hash).is_some() {
                batch.forgets.push(supplied.path);
            }
            return Ok(());
        }
        let cap = (plain.len() as u64).min(self.max_bytes) as usize;
        let extracted = match header {
            Some(mut header) => {
                let kept = header.cap_to(plain, cap);
                let at = batch.bytes.len();
                extend_redacted_prefix(&mut batch.bytes, plain, kept);
                serde_json::to_string(&header)
                    .ok()
                    .map(|json| (at, kept, json))
            }
            None => None,
        };
        let off = batch.bytes.len();
        extend_redacted_prefix(&mut batch.bytes, plain, cap);
        fold_body(&mut batch.bytes, off);
        let file_id = engine
            .shared
            .lock()
            .unwrap()
            .index
            .lookup_path(&supplied.path)
            .unwrap_or(0);
        batch.bodies.push(Body {
            path: supplied.path,
            off,
            len: batch.bytes.len() - off,
            meta: supplied.meta,
            existed: self.known(hash).is_some(),
            file_id,
            extracted,
        });
        if batch.bytes.len() >= BATCH_BYTES {
            self.commit_batch(engine, state, batch)?;
        }
        Ok(())
    }

    fn commit_batch(
        &self,
        engine: &Engine,
        state: &mut WorkerState,
        batch: &mut Batch,
    ) -> Result<(), ContentError> {
        // Clone the semantic handle before entering the store. Never take the
        // engine mutex while a content/semantic connection is locked.
        let semantic = engine.shared.lock().unwrap().semantic.clone();
        let forgets: Vec<&[u8]> = batch.forgets.iter().map(Vec::as_slice).collect();
        let bodies: Vec<_> = batch
            .bodies
            .iter()
            .map(|body| PreparedBody {
                path: &body.path,
                mtime_ns: body.meta.mtime_ns,
                size: body.meta.size,
                file_id: body.file_id,
                text: &batch.bytes[body.off..body.off + body.len],
                existed: body.existed,
                extracted: body
                    .extracted
                    .as_ref()
                    .map(|(off, len, json)| (&batch.bytes[*off..*off + *len], json.as_str())),
            })
            .collect();
        let embed_bodies = !self.on_battery.load(Ordering::Acquire);
        self.store.commit_batch_options(
            &forgets,
            &bodies,
            semantic.as_deref(),
            embed_bodies,
            |hash| {
                state.skipped.remove(&hash);
                state.pdf_pending.remove(&hash);
            },
        )?;
        self.bodies_indexed
            .fetch_add(batch.bodies.len() as u64, Ordering::Relaxed);
        self.bytes_indexed
            .fetch_add(batch.bytes.len() as u64, Ordering::Relaxed);
        self.files.store(self.store.file_count(), Ordering::Release);
        self.revision.fetch_add(1, Ordering::Release);
        batch.forgets.clear();
        batch.bodies.clear();
        batch.bytes.clear();
        Ok(())
    }
}

fn queue_path(path: &[u8]) -> Option<&[u8]> {
    let path = strip_slash(path);
    (!path.is_empty() && !path.contains(&b'\r') && !path.contains(&b'\n')).then_some(path)
}

fn same_meta(known: Option<KnownMeta>, meta: KnownMeta) -> bool {
    known.is_some_and(|known| meta_matches(known.mtime_ns, known.size, meta.mtime_ns, meta.size))
}

fn emit_pdf_line(path: &[u8]) {
    let emitter = *PDF_EMIT.lock().unwrap();
    if let Some(emitter) = emitter {
        let mut line = Vec::with_capacity(path.len() + 5);
        line.extend_from_slice(b"PDF ");
        line.extend_from_slice(path);
        line.push(b'\n');
        emitter(&line);
    }
}

fn stat_follow(path: &[u8]) -> Option<Metadata> {
    if path.len() > MAX_PATH_BYTES {
        return None;
    }
    fs::metadata(Path::new(OsStr::from_bytes(path))).ok()
}

fn metadata_key(metadata: &Metadata) -> KnownMeta {
    KnownMeta {
        mtime_ns: metadata.mtime() * 1_000_000_000 + metadata.mtime_nsec(),
        size: metadata.len(),
    }
}

fn metadata_flags(metadata: &Metadata) -> u32 {
    #[cfg(target_os = "macos")]
    {
        std::os::macos::fs::MetadataExt::st_flags(metadata)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = metadata;
        0
    }
}

/// Sniff the prefix before allocating/reading the remainder. The caller drops
/// partially appended bytes on Skip/Dataless. Metadata retains the full size.
fn read_body(path: &[u8], max_bytes: u64, out: &mut Vec<u8>, sniff_utf8: bool) -> ReadOutcome {
    if is_secret_name(path) || is_extracted_name(path) {
        return ReadOutcome::Skip;
    }
    #[cfg(target_os = "macos")]
    if stat_follow(path).is_some_and(|meta| metadata_flags(&meta) & SF_DATALESS != 0) {
        return ReadOutcome::Dataless;
    }
    let Ok(mut file) = File::open(Path::new(OsStr::from_bytes(path))) else {
        return ReadOutcome::Skip;
    };
    let Ok(metadata) = file.metadata() else {
        return ReadOutcome::Skip;
    };
    if metadata_flags(&metadata) & SF_DATALESS != 0 {
        return ReadOutcome::Dataless;
    }
    if !metadata.is_file() {
        return ReadOutcome::Skip;
    }
    let size = metadata.len();
    let limit = size.min(max_bytes) as usize;
    // rfrust L1: read past the cap, redact, then cut (see REDACT_LOOKAHEAD).
    let window = size.min(max_bytes.saturating_add(REDACT_LOOKAHEAD as u64)) as usize;
    let mut head = [0u8; SNIFF_BYTES];
    let head_cap = head.len().min(limit);
    let mut hn = 0;
    while hn < head_cap {
        match file.read(&mut head[hn..head_cap]) {
            Ok(0) => break,
            Ok(n) => hn += n,
            Err(_) => return ReadOutcome::Skip,
        }
    }
    if looks_binary(&head[..hn]) || (sniff_utf8 && !looks_utf8(&head[..hn])) {
        return ReadOutcome::Skip;
    }
    let start = out.len();
    out.resize(start + window, 0);
    out[start..start + hn].copy_from_slice(&head[..hn]);
    let mut got = hn;
    while got < window {
        match file.read(&mut out[start + got..start + window]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(_) => return ReadOutcome::Skip,
        }
    }
    // As in Zig, the read is bounded by the initial stat size; a file growing
    // during this read cannot contribute bytes beyond that original prefix.
    out.truncate(start + got);
    redact_secrets(&mut out[start..]);
    out.truncate(start + got.min(limit));
    fold_body(out, start);
    ReadOutcome::Ok
}

#[derive(Debug)]
pub enum RemapError {
    NoSnapshot,
    Snapshot(findit_core::snapshot::VerifyError),
}

/// `content.zig:remapSnapshot`: primary only; same generation/length is a no-op.
pub fn remap_snapshot(engine: &Engine) -> Result<(), RemapError> {
    let dir = engine.snapshot_dir().ok_or(RemapError::NoSnapshot)?;
    let view = findit_sys::mmap::map_verified_io(&dir.join(findit_core::snapshot::FILE_NAME))
        .map_err(RemapError::Snapshot)?;
    let bytes = view.bytes as u64;
    let generation = view.r#gen;
    if generation == engine.snapshot_gen.load(Ordering::Acquire)
        && bytes == engine.snapshot_bytes.load(Ordering::Acquire)
    {
        return Ok(());
    }
    let next = engine.gens.create(generation, view.clone());
    {
        let mut shared = engine.shared.lock().unwrap();
        shared.index.publish_snapshot(view);
        engine.gens.publish(next);
        engine
            .record_count
            .store(shared.index.live_count(), Ordering::Release);
    }
    engine.snapshot_gen.store(generation, Ordering::Release);
    engine.snapshot_bytes.store(bytes, Ordering::Release);
    if engine.read_only {
        engine.refresh_recents_on_tick();
    }
    if let Some(content) = engine.shared.lock().unwrap().content.clone() {
        content.pdf_clear.store(true, Ordering::Release);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finishing_a_degraded_read_does_not_restart_a_completed_repair() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let source = root.join("tree");
        fs::create_dir(&source).unwrap();
        let file = source.join("file.txt");
        fs::write(&file, "orchard").unwrap();
        let support = root.join("support");
        let store = Store::open(Some(&support), true, 0).unwrap();
        store
            .put_body(file.as_os_str().as_bytes(), 1, 7, 0, b"orchard", None)
            .unwrap();
        drop(store);
        let mut opts = crate::Options::new(vec![source.as_os_str().as_bytes().to_vec()]);
        opts.app_support_dir = Some(support.as_os_str().as_bytes().to_vec());
        opts.persist = true;
        opts.index_content = true;
        opts.external_content = true;
        let app = Engine::create(opts).unwrap();
        app.wait_idle();
        let marker = ContentIndexer::marker_path(&support);
        File::create_new(&marker).unwrap();
        {
            let shared = app.shared.lock().unwrap();
            let reader = shared.content.as_ref().unwrap();
            let cutoff = AtomicU64::new(0);
            let results = reader
                .match_ids(
                    &shared.index,
                    &[b"orchard"],
                    true,
                    1,
                    |_| {
                        fs::remove_file(&marker).unwrap();
                        true
                    },
                    crate::search::Cancellation::new(&cutoff, 1),
                )
                .unwrap();
            assert_eq!(results.len(), 1);
            assert!(!marker.exists());
        }
        app.destroy();
    }

    // The six inline content.zig tests for extension/sniff, secret basenames,
    // redaction, metadata, folding and FTS quoting live beside their reused
    // implementations in findit-store::content::tests.

    #[test]
    fn body_scope_distinguishes_all_none_and_component_boundaries() {
        let mut scope = BodyScope::default();
        assert!(!scope.skips(b"/root/file.txt"));
        scope.roots = Some(Vec::new());
        assert!(scope.skips(b"/root/file.txt"));
        scope.roots = Some(vec![b"/root".to_vec()]);
        assert!(!scope.skips(b"/root/file.txt"));
        assert!(scope.skips(b"/root2/file.txt"));
        scope.exclude.push(b"/root/private/".to_vec());
        assert!(scope.skips(b"/root/private/key.txt"));
        assert!(!scope.skips(b"/root/private2/key.txt"));
    }

    #[test]
    fn body_reader_caps_redacts_and_folds_without_touching_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("body.txt");
        fs::write(&path, "my Résumé ghp_Secret trailing").unwrap();
        let mut out = b"HEAD\n".to_vec();
        assert_eq!(
            read_body(path.as_os_str().as_bytes(), 23, &mut out, false),
            ReadOutcome::Ok
        );
        assert_eq!(&out, b"HEAD\nmy resume            ");
        assert!(metadata_key(&fs::metadata(path).unwrap()).size > 23);
    }

    /// rfrust L1: a secret that starts before the cap and is cut by it is
    /// blanked whole (the cut prefix alone is no longer a recognisable key).
    #[test]
    fn body_reader_redacts_a_secret_cut_by_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cut.txt");
        let body = format!(
            "{} AKIAABCDEFGHIJKLMNOP sk-{} end",
            "x".repeat(20),
            "a".repeat(30)
        );
        fs::write(&path, &body).unwrap();
        for cap in [26u64, 30, 34, 40, 50, 60] {
            let mut out = Vec::new();
            assert_eq!(
                read_body(path.as_os_str().as_bytes(), cap, &mut out, false),
                ReadOutcome::Ok
            );
            assert_eq!(out.len(), cap as usize);
            let text = String::from_utf8_lossy(&out);
            assert!(
                !text.contains("AKIA") && !text.contains("ABCDE"),
                "cap {cap}: {text:?}"
            );
            assert!(!text.contains("sk-a"), "cap {cap}: {text:?}");
        }
    }

    #[test]
    fn body_reader_rejects_binary_secret_pdf_and_non_utf8_extensionless() {
        let dir = tempfile::tempdir().unwrap();
        for (name, bytes, sniff) in [
            ("binary.txt", &b"abc\0xyz"[..], false),
            ("credentials.json", &b"secret"[..], false),
            ("document.PDF", &b"raw pdf"[..], false),
            ("document.docx", &b"raw office"[..], false),
            ("document.odt", &b"raw office"[..], false),
            ("document.xlsx", &b"raw office"[..], false),
            ("document.pptx", &b"raw office"[..], false),
            ("README", &b"invalid\xff"[..], true),
        ] {
            let path = dir.path().join(name);
            fs::write(&path, bytes).unwrap();
            let mut out = b"prefix".to_vec();
            assert_eq!(
                read_body(path.as_os_str().as_bytes(), 100, &mut out, sniff),
                ReadOutcome::Skip
            );
            assert_eq!(out, b"prefix");
        }
    }

    #[test]
    fn body_reader_sniffs_only_the_first_window() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("body.txt");
        let mut bytes = vec![b'a'; SNIFF_BYTES];
        bytes.push(0);
        fs::write(&path, &bytes).unwrap();
        let mut out = Vec::new();
        assert_eq!(
            read_body(path.as_os_str().as_bytes(), 1024, &mut out, false),
            ReadOutcome::Ok
        );
        assert_eq!(out, bytes);
    }

    #[test]
    fn live_queue_rejects_line_breaks_and_strips_slashes() {
        assert_eq!(queue_path(b"/tmp/file///"), Some(&b"/tmp/file"[..]));
        assert_eq!(queue_path(b"/tmp/a\nb"), None);
        assert_eq!(queue_path(b"/tmp/a\rb"), None);
        assert_eq!(queue_path(b""), None);
    }

    #[test]
    fn default_body_skipped_excludes_media_libraries_and_claude_worktrees() {
        assert!(default_body_skipped(
            b"/Users/u/Pictures/Photos Library.photoslibrary/database/Photos.sqlite"
        ));
        assert!(default_body_skipped(
            b"/Users/u/Music/Music Library.musiclibrary/Library.musicdb"
        ));
        assert!(default_body_skipped(
            b"/Users/u/Documents/repo/.claude/worktrees/agent-123/notes.md"
        ));
        assert!(!default_body_skipped(b"/Users/u/Documents/repo/notes.md"));
        assert!(!default_body_skipped(b"/Users/u/Documents/repo/.claude/CLAUDE.md"));
    }

    static BATTERY_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn binary_extensionless_skip_is_cached_across_scans() {
        let _battery = BATTERY_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let source = root.join("tree");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("MachOBinary"), b"\xcf\xfa\xed\xfe\x00\x01\x02").unwrap();
        fs::write(source.join("note.txt"), b"steady battery test").unwrap();
        let support = root.join("support");
        let mut opts = crate::Options::new(vec![source.as_os_str().as_bytes().to_vec()]);
        opts.app_support_dir = Some(support.as_os_str().as_bytes().to_vec());
        opts.persist = true;
        opts.index_content = true;
        let app = Engine::create(opts).unwrap();
        app.wait_idle();
        let content = app.shared.lock().unwrap().content.clone().unwrap();
        let first_skips = content.bodies_skipped.load(Ordering::Acquire);
        assert_eq!(first_skips, 1);
        content.request_scan();
        content.wait_idle();
        assert_eq!(
            content.bodies_skipped.load(Ordering::Acquire),
            first_skips,
            "unchanged binary extensionless file must not be re-opened on subsequent scans"
        );
        app.destroy();
    }

    #[test]
    fn battery_mode_defers_background_scan_until_ac_power_returns() {
        let _battery = BATTERY_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let source = root.join("tree");
        fs::create_dir(&source).unwrap();
        let file = source.join("battery.txt");
        fs::write(&file, b"deferred until plugged in").unwrap();
        let support = root.join("support");
        set_initial_on_battery(true);
        let mut opts = crate::Options::new(vec![source.as_os_str().as_bytes().to_vec()]);
        opts.app_support_dir = Some(support.as_os_str().as_bytes().to_vec());
        opts.persist = true;
        opts.index_content = true;
        let app = Engine::create(opts).unwrap();
        set_initial_on_battery(false);
        app.wait_idle();
        let content = app.shared.lock().unwrap().content.clone().unwrap();
        assert_eq!(
            content.scans.load(Ordering::Acquire),
            0,
            "initial background scan stays paused while on battery"
        );
        // Live single-file edits still index promptly on battery.
        let live = source.join("live-edit.txt");
        fs::write(&live, b"edited while unplugged").unwrap();
        content.enqueue_path(live.as_os_str().as_bytes());
        content.wait_idle();
        assert_eq!(content.files(), 1);
        // Returning to AC power resumes the deferred background scan automatically.
        content.set_on_battery(false);
        let deadline = Instant::now() + Duration::from_secs(3);
        while content.files() < 2 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(content.files(), 2);
        assert!(content.scans.load(Ordering::Acquire) >= 1);
        app.destroy();
    }
}
