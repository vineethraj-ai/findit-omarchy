//! On-device semantic search store (`<app_support_dir>/index/semantic.sqlite`, `engine/src/semantic.zig`).

use std::cmp::Ordering as CmpOrdering;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, LazyLock, Mutex, RwLock};

use findit_core::text::fold;
use rusqlite::{Connection, OpenFlags, params};

use crate::wyhash::wyhash;

pub const DB_NAME: &str = "semantic.sqlite";
pub const DB_VERSION: u16 = 2;
pub const DEFAULT_TOP_K: usize = 200;
pub const EMBED_PREFIX_BYTES: usize = 8192;
pub const MAX_CHUNKS: usize = 8;
pub const CHUNK_CHARS: usize = 400;
pub const CHUNK_SOFT_CHARS: usize = 280;
pub const SNIPPET_CHARS: usize = 200;
pub const MAX_DIM: usize = 4096;

pub const MODEL_CONTEXTUAL: u16 = 1;
pub const MODEL_SENTENCE: u16 = 2;
pub const MODEL_WORD: u16 = 3;
pub const MODEL_GLOVE: u16 = 4;

pub type EmbedCallback = Arc<dyn Fn(&[u8], &mut [f32]) -> bool + Send + Sync>;

#[derive(Clone)]
pub struct Embedder {
    pub call: EmbedCallback,
    pub dim: usize,
    pub model_id: u16,
}

static G_EMBEDDER: LazyLock<Mutex<Option<Embedder>>> = LazyLock::new(|| Mutex::new(None));

pub fn set_embedder(e: Option<Embedder>) {
    let mut guard = G_EMBEDDER.lock().unwrap();
    if let Some(ref v) = e
        && (v.dim == 0 || v.dim > MAX_DIM)
    {
        *guard = None;
        return;
    }
    *guard = e;
}

pub fn embedder() -> Option<Embedder> {
    G_EMBEDDER.lock().unwrap().clone()
}

pub fn is_available() -> bool {
    embedder().is_some()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SemanticError {
    NoEmbedder,
    DimMismatch,
    EmptyText,
    EmbedFailed,
    BadDim,
    Sqlite,
    NotFound,
}

impl From<rusqlite::Error> for SemanticError {
    fn from(_: rusqlite::Error) -> Self {
        SemanticError::Sqlite
    }
}

fn embed_with(e: &Embedder, text: &[u8], out: &mut [f32]) -> Result<(), SemanticError> {
    if out.len() != e.dim {
        return Err(SemanticError::DimMismatch);
    }
    if text.is_empty() {
        return Err(SemanticError::EmptyText);
    }
    if !(e.call)(text, out) {
        return Err(SemanticError::EmbedFailed);
    }
    normalize(out);
    Ok(())
}

pub fn embed(text: &[u8], out: &mut [f32]) -> Result<(), SemanticError> {
    let e = embedder().ok_or(SemanticError::NoEmbedder)?;
    embed_with(&e, text, out)
}

pub fn normalize(v: &mut [f32]) {
    let mut sum = 0.0f64;
    for &x in v.iter() {
        if !x.is_finite() {
            v.fill(0.0);
            return;
        }
        sum += f64::from(x) * f64::from(x);
    }
    if sum <= 0.0 {
        return;
    }
    let inv = (1.0 / sum.sqrt()) as f32;
    for x in v.iter_mut() {
        *x *= inv;
    }
}

#[inline]
pub fn cosine(a: &[f32], b: &[f32]) -> f32 {
    let n = a.len().min(b.len());
    let mut sum = 0.0f32;
    for i in 0..n {
        sum += a[i] * b[i];
    }
    sum
}

/// Deterministic bag-of-tokens hash embedder matching `engine/src/semantic.zig:hashedEmbed`.
pub fn hashed_embed(text: &[u8], out: &mut [f32]) -> bool {
    let dim = out.len();
    if dim == 0 {
        return false;
    }
    out.fill(0.0);
    const DELIMS: &[u8] = b" \t\r\n.,;:!?()[]{}<>\"'/\\|-_=+*&^%$#@~`";
    for tok in text.split(|b| DELIMS.contains(b)) {
        if tok.is_empty() {
            continue;
        }
        let mut lower = [0u8; 64];
        let n = tok.len().min(lower.len());
        for (i, &b) in tok[..n].iter().enumerate() {
            lower[i] = b.to_ascii_lowercase();
        }
        let word = &lower[..n];
        let h = wyhash(0x5EED, word);
        let slot = (h as usize) % dim;
        let sign: f32 = if ((h >> 63) & 1) == 1 { -1.0 } else { 1.0 };
        out[slot] += sign;
    }
    true
}

pub fn hashed_embedder(dim: usize) -> Embedder {
    hashed_embedder_model(dim, 0)
}

pub fn hashed_embedder_model(dim: usize, model_id: u16) -> Embedder {
    Embedder {
        call: Arc::new(hashed_embed),
        dim,
        model_id,
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Hit {
    pub path_hash: u64,
    pub score: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PackedVersion {
    pub schema: u16,
    pub model: u16,
    pub dim: u16,
}

pub struct Store {
    pub conn: Mutex<Connection>,
    pub dim: usize,
    pub model_id: u16,
    pub in_memory: bool,
    pub read_only: bool,
    pub count: AtomicU32,
    known: RwLock<HashSet<u64>>,
    skipped: RwLock<HashSet<u64>>,
    /// Read-only stores: the database path and its identity at open (rfrust H1).
    pub source: Option<(std::path::PathBuf, crate::ro::FileIdentity)>,
}

impl Store {
    /// Checkpoint the writer after its work becomes idle.
    pub fn checkpoint_idle(&self) -> rusqlite::Result<()> {
        if self.read_only {
            return Ok(());
        }
        crate::checkpoint_idle(&self.conn.lock().unwrap())
    }

    pub fn open(
        app_support_dir: Option<&Path>,
        persist: bool,
        dim: usize,
    ) -> Result<Self, SemanticError> {
        if dim == 0 || dim > MAX_DIM {
            return Err(SemanticError::BadDim);
        }
        let model_id = resolve_model_id(app_support_dir);
        let mut conn_opt: Option<Connection> = None;
        let mut in_memory = true;
        if persist
            && let Some(dir) = app_support_dir
            && let Ok(c) = Self::open_file_conn(dir, dim, model_id)
        {
            conn_opt = Some(c);
            in_memory = false;
        }
        let conn = match conn_opt {
            Some(c) => c,
            None => {
                let c = Connection::open_in_memory()?;
                Self::init_schema(&c, dim, model_id)?;
                c
            }
        };
        let known = Self::load_known(&conn);
        let store = Self {
            conn: Mutex::new(conn),
            dim,
            model_id,
            in_memory,
            read_only: false,
            count: AtomicU32::new(0),
            known: RwLock::new(known),
            skipped: RwLock::new(HashSet::new()),
            source: None,
        };
        store.refresh_count();
        Ok(store)
    }

    /// One-shot read-only open (L-01: no `-wal`/`-shm` sidecars).
    pub fn open_read_only(dir: &Path, dim: usize) -> Result<Self, SemanticError> {
        Self::open_read_only_mode(dir, dim, crate::ro::Mode::Snapshot)
    }

    /// Read-only open in `mode`; a long-lived reader beside a writer process
    /// passes [`crate::ro::Mode::Shared`] (rfrust H1).
    pub fn open_read_only_mode(
        dir: &Path,
        dim: usize,
        mode: crate::ro::Mode,
    ) -> Result<Self, SemanticError> {
        let path = dir.join("index").join(DB_NAME);
        let Some(identity) = crate::ro::FileIdentity::of(&path) else {
            return Err(SemanticError::NotFound);
        };
        let conn = crate::ro::open_mode(&path, mode)?;
        let model_id = resolve_model_id(Some(dir));
        let stored = Self::read_packed_conn(&conn)?;
        if !version_matches(stored, dim, model_id) {
            return Err(SemanticError::DimMismatch);
        }
        let store = Self {
            conn: Mutex::new(conn),
            dim,
            model_id,
            in_memory: false,
            read_only: true,
            count: AtomicU32::new(0),
            known: RwLock::new(HashSet::new()),
            skipped: RwLock::new(HashSet::new()),
            source: Some((path, identity)),
        };
        store.refresh_count();
        Ok(store)
    }

    fn open_file_conn(dir: &Path, dim: usize, model_id: u16) -> Result<Connection, SemanticError> {
        let idx_dir = dir.join("index");
        fs::create_dir_all(&idx_dir).map_err(|_| SemanticError::Sqlite)?;
        let path = idx_dir.join(DB_NAME);
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(&path, flags)?;
        Self::init_schema(&conn, dim, model_id)?;
        Ok(conn)
    }

    fn init_schema(conn: &Connection, dim: usize, model_id: u16) -> Result<(), SemanticError> {
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA journal_size_limit=67108864;
             PRAGMA synchronous=NORMAL;
             PRAGMA temp_store=MEMORY;",
        )?;
        let stored = Self::read_packed_conn(conn)?;
        if !version_matches(stored, dim, model_id) {
            conn.execute_batch("DROP TABLE IF EXISTS vec;")?;
        }
        conn.execute_batch(concat!(
            "CREATE TABLE IF NOT EXISTS vec (\n",
            "  path_hash INTEGER NOT NULL,\n",
            "  chunk_id INTEGER NOT NULL,\n",
            "  file_id INTEGER NOT NULL,\n",
            "  v BLOB NOT NULL,\n",
            "  snippet TEXT NOT NULL DEFAULT '',\n",
            "  PRIMARY KEY (path_hash, chunk_id)\n",
            ");",
        ))?;
        let bits: u32 = (((dim as u32) & 0xffff) << 16)
            | ((u32::from(model_id) & 0xff) << 8)
            | u32::from(DB_VERSION);
        conn.execute_batch(&format!("PRAGMA user_version={bits};"))?;
        Ok(())
    }

    fn read_packed_conn(conn: &Connection) -> Result<PackedVersion, SemanticError> {
        let raw: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        let bits = (raw as u64) as u32;
        Ok(PackedVersion {
            schema: (bits & 0xff) as u16,
            model: ((bits >> 8) & 0xff) as u16,
            dim: ((bits >> 16) & 0xffff) as u16,
        })
    }

    /// Embeds `text` only if the active embedder matches this store's
    /// dimension and model identity.
    pub fn embed(&self, text: &[u8], out: &mut [f32]) -> Result<(), SemanticError> {
        let e = embedder().ok_or(SemanticError::NoEmbedder)?;
        if e.dim != self.dim {
            return Err(SemanticError::DimMismatch);
        }
        if self.model_id != 0 && e.model_id != 0 && self.model_id != e.model_id {
            return Err(SemanticError::DimMismatch);
        }
        embed_with(&e, text, out)
    }

    fn refresh_count(&self) {
        let guard = self.conn.lock().unwrap();
        Self::refresh_count_locked(&guard, &self.count);
    }

    fn refresh_count_locked(conn: &Connection, count: &AtomicU32) {
        if let Ok(n) = conn.query_row::<i64, _, _>("SELECT count(*) FROM vec", [], |r| r.get(0)) {
            count.store(n.max(0) as u32, Ordering::Release);
        }
    }

    /// A read-only store whose database file was removed or replaced since it
    /// was opened; the caller reopens it.
    pub fn replaced_on_disk(&self) -> bool {
        self.source
            .as_ref()
            .is_some_and(|(path, id)| crate::ro::FileIdentity::of(path) != Some(*id))
    }

    pub fn vector_count(&self) -> u32 {
        if self.read_only {
            self.refresh_count();
        }
        self.count.load(Ordering::Acquire)
    }

    fn load_known(conn: &Connection) -> HashSet<u64> {
        let mut out = HashSet::new();
        if let Ok(mut stmt) = conn.prepare("SELECT DISTINCT path_hash FROM vec")
            && let Ok(mut rows) = stmt.query([])
        {
            while let Ok(Some(row)) = rows.next() {
                if let Ok(raw) = row.get::<_, i64>(0) {
                    out.insert(raw as u64);
                }
            }
        }
        out
    }

    pub fn contains(&self, hash: u64) -> bool {
        if !self.read_only {
            return self.known.read().unwrap().contains(&hash)
                || self.skipped.read().unwrap().contains(&hash);
        }
        let guard = self.conn.lock().unwrap();
        guard
            .query_row::<i64, _, _>(
                "SELECT 1 FROM vec WHERE path_hash=?1",
                params![hash as i64],
                |r| r.get(0),
            )
            .is_ok()
    }

    pub fn note_body(&self, path_hash: u64, file_id: u32, body: &[u8]) {
        if self.read_only || !is_available() {
            return;
        }
        let text = &body[..body.len().min(EMBED_PREFIX_BYTES)];
        if trim_ascii_ws(text).is_empty() {
            self.forget(path_hash);
            self.skipped.write().unwrap().insert(path_hash);
            return;
        }
        let mut fbuf = vec![0u8; text.len() * 4];
        let f_len = fold::fold(&mut fbuf, text).len();
        let folded = &fbuf[..f_len];
        if trim_ascii_ws(folded).is_empty() {
            self.forget(path_hash);
            self.skipped.write().unwrap().insert(path_hash);
            return;
        }
        let mut spans = [(0usize, 0usize); MAX_CHUNKS];
        let n = split_chunks(folded, &mut spans);
        if n == 0 {
            self.forget(path_hash);
            self.skipped.write().unwrap().insert(path_hash);
            return;
        }
        let mut vecs = vec![0.0f32; n * self.dim];
        let mut snippets: Vec<String> = Vec::with_capacity(n);
        for (i, &(start, end)) in spans[..n].iter().enumerate() {
            let chunk = &folded[start..end];
            if self
                .embed(chunk, &mut vecs[i * self.dim..(i + 1) * self.dim])
                .is_err()
            {
                self.skipped.write().unwrap().insert(path_hash);
                return;
            }
            snippets.push(fill_snippet(chunk));
        }
        self.write_chunks(path_hash, file_id, &vecs, &snippets);
    }

    pub fn put(&self, path_hash: u64, file_id: u32, vec: &[f32]) {
        if self.read_only || vec.len() != self.dim {
            return;
        }
        self.write_chunks(path_hash, file_id, vec, &[String::new()]);
    }

    fn write_chunks(&self, path_hash: u64, file_id: u32, vecs: &[f32], snippets: &[String]) {
        let n = snippets.len();
        if self.read_only || n > MAX_CHUNKS || vecs.len() != n * self.dim {
            return;
        }
        let guard = self.conn.lock().unwrap();
        if guard.execute_batch("BEGIN IMMEDIATE;").is_err() {
            return;
        }
        let Ok(removed) = guard.execute(
            "DELETE FROM vec WHERE path_hash = ?1",
            params![path_hash as i64],
        ) else {
            let _ = guard.execute_batch("ROLLBACK;");
            return;
        };
        for (chunk_id, snippet) in snippets.iter().enumerate() {
            let v_slice = &vecs[chunk_id * self.dim..(chunk_id + 1) * self.dim];
            let mut blob = Vec::with_capacity(v_slice.len() * 4);
            for &f in v_slice {
                blob.extend_from_slice(&f.to_le_bytes());
            }
            if guard
                .execute(
                    "INSERT OR REPLACE INTO vec(path_hash, chunk_id, file_id, v, snippet) VALUES(?1, ?2, ?3, ?4, ?5)",
                    params![
                        path_hash as i64,
                        chunk_id as i32,
                        i64::from(file_id),
                        blob,
                        snippet.as_str()
                    ],
                )
                .is_err()
            {
                let _ = guard.execute_batch("ROLLBACK;");
                return;
            }
        }
        if guard.execute_batch("COMMIT;").is_err() {
            let _ = guard.execute_batch("ROLLBACK;");
            return;
        }
        // M2-109: the cached count moves by this transaction's delta (rows
        // for one path_hash were deleted, then `n` inserted) instead of a
        // `count(*)` scan per write; the connection mutex orders updates.
        Self::adjust_count(&self.count, removed, n);
        drop(guard);
        self.skipped.write().unwrap().remove(&path_hash);
        if n > 0 {
            self.known.write().unwrap().insert(path_hash);
        } else {
            self.known.write().unwrap().remove(&path_hash);
        }
    }

    pub fn forget(&self, path_hash: u64) {
        if self.read_only {
            return;
        }
        let guard = self.conn.lock().unwrap();
        if let Ok(removed) = guard.execute(
            "DELETE FROM vec WHERE path_hash = ?1",
            params![path_hash as i64],
        ) {
            Self::adjust_count(&self.count, removed, 0);
        }
        drop(guard);
        self.known.write().unwrap().remove(&path_hash);
        self.skipped.write().unwrap().remove(&path_hash);
    }

    /// Applies one write's row delta to the cached count. Callers hold the
    /// connection mutex, so load-then-store cannot interleave with another
    /// writer of this store.
    fn adjust_count(count: &AtomicU32, removed: usize, added: usize) {
        let now = i64::from(count.load(Ordering::Acquire)) - removed as i64 + added as i64;
        count.store(now.clamp(0, i64::from(u32::MAX)) as u32, Ordering::Release);
    }

    pub fn chunk_count(&self, path_hash: u64) -> u32 {
        let guard = self.conn.lock().unwrap();
        guard
            .query_row::<i64, _, _>(
                "SELECT count(*) FROM vec WHERE path_hash=?1",
                params![path_hash as i64],
                |r| r.get(0),
            )
            .unwrap_or(0)
            .max(0) as u32
    }

    pub fn copy_snippet<'a>(&self, path_hash: u64, chunk_id: u32, dest: &'a mut [u8]) -> &'a [u8] {
        let guard = self.conn.lock().unwrap();
        let Ok(s) = guard.query_row::<String, _, _>(
            "SELECT snippet FROM vec WHERE path_hash=?1 AND chunk_id=?2",
            params![path_hash as i64, chunk_id as i32],
            |r| r.get(0),
        ) else {
            return &dest[..0];
        };
        let bytes = s.as_bytes();
        let take = dest.len().min(bytes.len());
        dest[..take].copy_from_slice(&bytes[..take]);
        &dest[..take]
    }

    pub fn search(
        &self,
        query_vec: &[f32],
        k: usize,
        min_score: f32,
        out: &mut Vec<Hit>,
    ) -> Result<(), SemanticError> {
        if query_vec.len() != self.dim {
            return Err(SemanticError::DimMismatch);
        }
        if k == 0 {
            return Ok(());
        }
        let want_bytes = 4 * self.dim;
        let guard = self.conn.lock().unwrap();
        let mut stmt = guard.prepare_cached("SELECT path_hash, v FROM vec")?;
        let mut rows = stmt.query([])?;
        let mut best: HashMap<u64, f32> = HashMap::new();
        while let Some(r) = rows.next()? {
            let hash_i64: i64 = r.get(0)?;
            let blob = r.get_ref(1)?.as_blob().map_err(rusqlite::Error::from)?;
            if blob.len() != want_bytes {
                return Err(SemanticError::DimMismatch);
            }
            let score = cosine_le_bytes(query_vec, blob);
            if score < min_score {
                continue;
            }
            let hash = hash_i64 as u64;
            let entry = best.entry(hash).or_insert(score);
            if score > *entry {
                *entry = score;
            }
        }
        drop(rows);
        drop(stmt);
        drop(guard);

        let mut heap: BinaryHeap<MinHit> = BinaryHeap::with_capacity(k.min(best.len()));
        for (path_hash, score) in best {
            let item = MinHit(Hit { path_hash, score });
            if heap.len() < k {
                heap.push(item);
            } else if let Some(mut worst) = heap.peek_mut()
                && item < *worst
            {
                *worst = item;
            }
        }
        out.extend(heap.into_sorted_vec().into_iter().map(|m| m.0));
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct MinHit(Hit);

impl PartialEq for MinHit {
    fn eq(&self, other: &Self) -> bool {
        self.0.score.to_bits() == other.0.score.to_bits() && self.0.path_hash == other.0.path_hash
    }
}

impl Eq for MinHit {}

impl PartialOrd for MinHit {
    fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
        Some(self.cmp(other))
    }
}

impl Ord for MinHit {
    fn cmp(&self, other: &Self) -> CmpOrdering {
        // Inverted ordering: the worst retained top-k item sits at the heap root.
        other
            .0
            .score
            .total_cmp(&self.0.score)
            .then_with(|| self.0.path_hash.cmp(&other.0.path_hash))
    }
}

#[inline]
fn cosine_le_bytes(query: &[f32], bytes: &[u8]) -> f32 {
    let mut sum = 0.0f32;
    for (&q, chunk) in query.iter().zip(bytes.as_chunks::<4>().0) {
        sum += q * f32::from_le_bytes(*chunk);
    }
    sum
}

fn version_matches(ver: PackedVersion, dim: usize, model_id: u16) -> bool {
    ver.schema == DB_VERSION && ver.model == (model_id & 0xff) && ver.dim == (dim as u16)
}

pub fn copy_vector(dst: &mut [f32], bytes: &[u8]) {
    for (slot, chunk) in dst.iter_mut().zip(bytes.as_chunks::<4>().0) {
        *slot = f32::from_le_bytes(*chunk);
    }
}

fn resolve_model_id(app_support_dir: Option<&Path>) -> u16 {
    if let Some(e) = embedder()
        && e.model_id != 0
    {
        return e.model_id;
    }
    let Some(dir) = app_support_dir else {
        return 0;
    };
    read_model_id_file(dir).unwrap_or(0)
}

fn read_model_id_file(dir: &Path) -> Option<u16> {
    let path = dir.join("models").join("semantic-model-id");
    let raw = fs::read_to_string(path).ok()?;
    let text = raw.trim();
    if text.is_empty() || text.len() > 3 {
        return None;
    }
    let id: u16 = text.parse().ok()?;
    if id == 0 || id > 255 {
        return None;
    }
    Some(id)
}

#[inline]
fn is_ascii_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r')
}

#[inline]
fn trim_ascii_ws(mut s: &[u8]) -> &[u8] {
    while let Some(&b) = s.first() {
        if is_ascii_space(b) {
            s = &s[1..];
        } else {
            break;
        }
    }
    while let Some(&b) = s.last() {
        if is_ascii_space(b) {
            s = &s[..s.len() - 1];
        } else {
            break;
        }
    }
    s
}

#[inline]
fn utf8_len(s: &[u8]) -> usize {
    if s.is_empty() {
        return 1;
    }
    let b = s[0];
    let need = if b < 0x80 {
        1
    } else if (b & 0xE0) == 0xC0 {
        2
    } else if (b & 0xF0) == 0xE0 {
        3
    } else if (b & 0xF8) == 0xF0 {
        4
    } else {
        1
    };
    if need > s.len() { 1 } else { need }
}

fn next_chunk(text: &[u8], from: usize) -> Option<(usize, usize)> {
    let mut i = from;
    while i < text.len() && is_ascii_space(text[i]) {
        i += 1;
    }
    if i >= text.len() {
        return None;
    }
    let start = i;
    let mut chars = 0usize;
    let mut last_break = start;
    while i < text.len() && chars < CHUNK_CHARS {
        if is_ascii_space(text[i]) && chars >= CHUNK_SOFT_CHARS {
            last_break = i;
        }
        let n = utf8_len(&text[i..]);
        i += n;
        chars += 1;
    }
    let mut end = i;
    if i < text.len() && last_break > start {
        end = last_break;
    }
    while end > start && is_ascii_space(text[end - 1]) {
        end -= 1;
    }
    if end <= start {
        return None;
    }
    Some((start, end))
}

fn split_chunks(text: &[u8], out: &mut [(usize, usize); MAX_CHUNKS]) -> usize {
    let mut n = 0usize;
    let mut from = 0usize;
    while n < MAX_CHUNKS {
        let Some((start, end)) = next_chunk(text, from) else {
            break;
        };
        if end <= from {
            break;
        }
        out[n] = (start, end);
        n += 1;
        from = end;
    }
    n
}

fn fill_snippet(src: &[u8]) -> String {
    let mut dst = Vec::with_capacity(SNIPPET_CHARS * 4);
    let mut chars = 0usize;
    let mut pending_space = false;
    let mut i = 0usize;
    while i < src.len() && chars < SNIPPET_CHARS {
        if is_ascii_space(src[i]) {
            if !dst.is_empty() {
                pending_space = true;
            }
            i += 1;
            continue;
        }
        let cl = utf8_len(&src[i..]);
        let extra = usize::from(pending_space);
        if dst.len() + extra + cl > SNIPPET_CHARS * 4 {
            break;
        }
        if pending_space {
            dst.push(b' ');
            chars += 1;
            pending_space = false;
            if chars >= SNIPPET_CHARS {
                break;
            }
        }
        dst.extend_from_slice(&src[i..i + cl]);
        chars += 1;
        i += cl;
    }
    while dst.last() == Some(&b' ') {
        dst.pop();
    }
    String::from_utf8_lossy(&dst).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Serializes tests that mutate the process-wide `G_EMBEDDER` state.
    static TEST_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

    fn serial() -> std::sync::MutexGuard<'static, ()> {
        TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[test]
    fn semantic_normalize_and_cosine() {
        let mut v = [3.0f32, 4.0];
        normalize(&mut v);
        assert!((v[0] - 0.6).abs() < 0.0001);
        assert!((v[1] - 0.8).abs() < 0.0001);
        assert!((cosine(&v, &v) - 1.0).abs() < 0.0001);

        let mut z = [0.0f32, 0.0];
        normalize(&mut z);
        assert_eq!(0.0, cosine(&z, &v));

        let mut bad = [f32::INFINITY, 1.0];
        normalize(&mut bad);
        assert_eq!(0.0, bad[0]);
        assert_eq!(0.0, bad[1]);
    }

    #[test]
    fn semantic_hashed_embedder_is_deterministic_and_discriminates() {
        let _g = serial();
        const DIM: usize = 256;
        set_embedder(Some(hashed_embedder(DIM)));
        let mut a1 = [0.0f32; DIM];
        let mut a2 = [0.0f32; DIM];
        embed(b"quarterly budget contractor march invoice", &mut a1).unwrap();
        embed(b"quarterly budget contractor march invoice", &mut a2).unwrap();
        assert!((cosine(&a1, &a2) - 1.0).abs() < 0.0001);

        let mut related = [0.0f32; DIM];
        let mut unrelated = [0.0f32; DIM];
        embed(b"contractor invoice march", &mut related).unwrap();
        embed(b"photographs cat garden sunset", &mut unrelated).unwrap();
        assert!(cosine(&a1, &related) > cosine(&a1, &unrelated));
        assert!(cosine(&a1, &related) > 0.5);
        set_embedder(None);
    }

    #[test]
    fn semantic_embed_refuses_without_an_embedder_or_on_a_dim_mismatch() {
        let _g = serial();
        set_embedder(None);
        let mut v = [0.0f32; 8];
        assert_eq!(Err(SemanticError::NoEmbedder), embed(b"x", &mut v));

        set_embedder(Some(hashed_embedder(16)));
        assert_eq!(Err(SemanticError::DimMismatch), embed(b"x", &mut v));
        let mut ok = [0.0f32; 16];
        assert_eq!(Err(SemanticError::EmptyText), embed(b"", &mut ok));
        set_embedder(None);
    }

    #[test]
    fn semantic_a_bad_dimension_is_refused_rather_than_stored() {
        let _g = serial();
        set_embedder(Some(hashed_embedder(0)));
        assert!(!is_available());
        set_embedder(Some(hashed_embedder(MAX_DIM + 1)));
        assert!(!is_available());
        set_embedder(None);
    }

    /// M2-109: the cached vector count follows every write without a
    /// `count(*)` per call, and matches the table after replace, multi-chunk
    /// rewrite, forget of present and absent paths, and reopen.
    #[test]
    fn semantic_cached_vector_count_matches_the_table_after_every_write() {
        let _g = serial();
        const DIM: usize = 8;
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(Some(tmp.path()), true, DIM).unwrap();
        assert!(!store.in_memory);
        let table = |s: &Store| -> u32 {
            s.conn
                .lock()
                .unwrap()
                .query_row("SELECT count(*) FROM vec", [], |r| r.get::<_, i64>(0))
                .unwrap() as u32
        };
        let v = [0.5f32; DIM];
        let three = [0.25f32; DIM * 3];
        let snippets = vec![String::new(); 3];
        type Step<'a> = (&'a str, Box<dyn Fn(&Store) + 'a>);
        let steps: Vec<Step> = vec![
            ("put 1", Box::new(|s: &Store| s.put(1, 1, &v))),
            ("put 2", Box::new(|s: &Store| s.put(2, 2, &v))),
            ("replace 1", Box::new(|s: &Store| s.put(1, 1, &v))),
            (
                "3 chunks for 2",
                Box::new(|s: &Store| s.write_chunks(2, 2, &three, &snippets)),
            ),
            ("back to 1 chunk", Box::new(|s: &Store| s.put(2, 2, &v))),
            ("forget 1", Box::new(|s: &Store| s.forget(1))),
            ("forget absent", Box::new(|s: &Store| s.forget(99))),
            (
                "bad dim refused",
                Box::new(|s: &Store| s.put(3, 3, &[1.0; 3])),
            ),
        ];
        for (what, step) in &steps {
            step(&store);
            assert_eq!(store.vector_count(), table(&store), "{what}");
        }
        assert_eq!(store.vector_count(), 1);
        drop(store);
        let again = Store::open(Some(tmp.path()), true, DIM).unwrap();
        assert_eq!(again.vector_count(), 1, "reopen recounts once");
    }

    #[test]
    fn semantic_store_round_trip_and_top_k_ordering() {
        let _g = serial();
        const DIM: usize = 256;
        set_embedder(Some(hashed_embedder(DIM)));
        let store = Store::open(None, false, DIM).unwrap();
        assert!(store.in_memory);

        store.note_body(1, 101, b"quarterly budget contractor march");
        store.note_body(2, 102, b"photographs cat garden sunset");
        store.note_body(3, 103, b"invoice contractor march work");
        assert_eq!(3, store.vector_count());

        let mut q = [0.0f32; DIM];
        embed(b"contractor invoice march", &mut q).unwrap();

        let mut hits = Vec::new();
        store.search(&q, DEFAULT_TOP_K, -1.0, &mut hits).unwrap();
        assert_eq!(3, hits.len());
        assert_ne!(2, hits[0].path_hash);
        assert_ne!(2, hits[1].path_hash);
        assert_eq!(2, hits[2].path_hash);
        assert!(hits[0].score >= hits[1].score);

        let mut one = Vec::new();
        store.search(&q, 1, -1.0, &mut one).unwrap();
        assert_eq!(1, one.len());

        store.forget(2);
        assert_eq!(2, store.vector_count());
        let mut after = Vec::new();
        store.search(&q, DEFAULT_TOP_K, -1.0, &mut after).unwrap();
        assert!(after.iter().all(|h| h.path_hash != 2));
        drop(store);
        set_embedder(None);
    }

    #[test]
    fn semantic_re_noting_a_body_replaces_its_vector() {
        let _g = serial();
        const DIM: usize = 32;
        set_embedder(Some(hashed_embedder(DIM)));
        let store = Store::open(None, false, DIM).unwrap();

        store.note_body(7, 700, b"alpha beta gamma");
        assert_eq!(1, store.vector_count());
        store.note_body(7, 700, b"completely different words entirely");
        assert_eq!(1, store.vector_count());

        let mut q = [0.0f32; DIM];
        embed(b"completely different words entirely", &mut q).unwrap();
        let mut hits = Vec::new();
        store.search(&q, 10, -1.0, &mut hits).unwrap();
        assert_eq!(1, hits.len());
        assert!(hits[0].score > 0.9);
        drop(store);
        set_embedder(None);
    }

    #[test]
    fn semantic_an_empty_body_drops_any_existing_vector() {
        let _g = serial();
        const DIM: usize = 32;
        set_embedder(Some(hashed_embedder(DIM)));
        let store = Store::open(None, false, DIM).unwrap();

        store.note_body(9, 900, b"something");
        assert_eq!(1, store.vector_count());
        store.note_body(9, 900, b"   \n\t  ");
        assert_eq!(0, store.vector_count());
        drop(store);
        set_embedder(None);
    }

    #[test]
    fn semantic_no_embedder_means_nothing_is_indexed() {
        let _g = serial();
        set_embedder(None);
        let store = Store::open(None, false, 32).unwrap();
        store.note_body(1, 1, b"text that would otherwise be embedded");
        assert_eq!(0, store.vector_count());
    }

    #[test]
    fn semantic_copy_unaligned_sqlite_vector_bytes_into_aligned_storage() {
        let expected = [1.0f32, -2.0, 3.5];
        let mut bytes = [0u8; 13];
        for (i, &f) in expected.iter().enumerate() {
            bytes[1 + i * 4..1 + (i + 1) * 4].copy_from_slice(&f.to_le_bytes());
        }
        let mut vector = [0.0f32; 3];
        copy_vector(&mut vector, &bytes[1..]);
        assert_eq!(expected, vector);
    }

    #[test]
    fn semantic_a_body_is_chunked_the_best_chunk_wins_and_the_snippet_is_kept() {
        let _g = serial();
        const DIM: usize = 256;
        set_embedder(Some(hashed_embedder(DIM)));
        let store = Store::open(None, false, DIM).unwrap();

        let mut early = vec![b'a'; CHUNK_CHARS];
        early.extend_from_slice(b" uniquebeta token");
        store.note_body(1, 11, &early);
        assert_eq!(2, store.chunk_count(1));

        let mut capped = vec![b'b'; CHUNK_CHARS * (MAX_CHUNKS + 4)];
        capped.extend_from_slice(b" uniquebeta token");
        store.note_body(2, 22, &capped);
        assert_eq!(MAX_CHUNKS as u32, store.chunk_count(2));
        assert_eq!((MAX_CHUNKS + 2) as u32, store.vector_count());

        let mut snip = [0u8; SNIPPET_CHARS * 4];
        let head = store.copy_snippet(1, 0, &mut snip);
        assert_eq!(SNIPPET_CHARS, head.len());
        assert!(head.iter().all(|&b| b == b'a'));
        let tail = store.copy_snippet(1, 1, &mut snip);
        assert!(std::str::from_utf8(tail).unwrap().contains("uniquebeta"));
        assert!(tail.len() <= SNIPPET_CHARS * 4);

        let mut q = [0.0f32; DIM];
        embed(b"uniquebeta token", &mut q).unwrap();
        let mut hits = Vec::new();
        store.search(&q, DEFAULT_TOP_K, -1.0, &mut hits).unwrap();
        assert_eq!(2, hits.len());
        assert_eq!(1, hits[0].path_hash);
        assert!((hits[0].score - 1.0).abs() < 0.001);
        assert!(hits[0].score > hits[1].score);

        store.note_body(2, 22, b"short replacement");
        assert_eq!(1, store.chunk_count(2));
        assert_eq!(3, store.vector_count());
        drop(store);
        set_embedder(None);
    }

    #[test]
    fn semantic_model_id_change_rebuilds_the_semantic_db_and_read_only_refuses_a_mix() {
        let _g = serial();
        const DIM: usize = 32;
        set_embedder(Some(hashed_embedder_model(DIM, MODEL_SENTENCE)));
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();

        {
            let store = Store::open(Some(dir), true, DIM).unwrap();
            store.note_body(1, 1, b"alpha beta gamma");
            assert_eq!(1, store.vector_count());
        }
        {
            let store = Store::open(Some(dir), true, DIM).unwrap();
            assert_eq!(1, store.vector_count());
        }
        set_embedder(Some(hashed_embedder_model(DIM, MODEL_CONTEXTUAL)));
        {
            let store = Store::open(Some(dir), true, DIM).unwrap();
            assert_eq!(0, store.vector_count());
        }
        set_embedder(Some(hashed_embedder_model(DIM, MODEL_SENTENCE)));
        {
            let store = Store::open(Some(dir), true, DIM).unwrap();
            store.note_body(1, 1, b"alpha beta gamma");
        }
        set_embedder(Some(hashed_embedder_model(DIM, MODEL_WORD)));
        assert!(matches!(
            Store::open_read_only(dir, DIM),
            Err(SemanticError::DimMismatch)
        ));
        set_embedder(Some(hashed_embedder_model(16, MODEL_SENTENCE)));
        assert!(matches!(
            Store::open_read_only(dir, 16),
            Err(SemanticError::DimMismatch)
        ));
        set_embedder(Some(hashed_embedder_model(DIM, MODEL_SENTENCE)));
        let ok = Store::open_read_only(dir, DIM).unwrap();
        assert_eq!(1, ok.vector_count());
        drop(ok);
        set_embedder(None);
    }

    #[test]
    fn semantic_a_pre_chunk_user_version_and_a_model_id_file_each_force_a_rebuild() {
        let _g = serial();
        const DIM: usize = 32;
        set_embedder(Some(hashed_embedder(DIM)));
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        fs::create_dir_all(dir.join("models")).unwrap();
        fs::write(dir.join("models/semantic-model-id"), b"4\n").unwrap();

        {
            let store = Store::open(Some(dir), true, DIM).unwrap();
            store.note_body(1, 1, b"alpha beta gamma");
            assert_eq!(1, store.vector_count());
        }
        {
            let db_path = dir.join("index").join(DB_NAME);
            let conn = Connection::open(&db_path).unwrap();
            let old_ver = ((DIM as i64) << 16) | 1;
            conn.execute_batch(&format!("PRAGMA user_version={old_ver};"))
                .unwrap();
        }
        {
            let store = Store::open(Some(dir), true, DIM).unwrap();
            assert_eq!(0, store.vector_count());
            store.note_body(1, 1, b"alpha beta gamma");
            assert_eq!(1, store.vector_count());
        }
        {
            fs::write(dir.join("models/semantic-model-id"), b"2\n").unwrap();
            let store = Store::open(Some(dir), true, DIM).unwrap();
            assert_eq!(0, store.vector_count());
        }
        set_embedder(None);
    }

    #[test]
    fn semantic_an_open_store_of_another_model_fails_embed_so_sem_is_a_filter_error() {
        let _g = serial();
        set_embedder(Some(hashed_embedder_model(16, MODEL_SENTENCE)));
        let store = Store::open(None, false, 16).unwrap();
        let mut v = [0.0f32; 16];
        store.embed(b"hello there", &mut v).unwrap();
        set_embedder(Some(hashed_embedder_model(16, MODEL_CONTEXTUAL)));
        assert_eq!(
            Err(SemanticError::DimMismatch),
            store.embed(b"hello there", &mut v)
        );
        set_embedder(Some(hashed_embedder_model(8, MODEL_SENTENCE)));
        let mut w = [0.0f32; 8];
        assert_eq!(
            Err(SemanticError::DimMismatch),
            store.embed(b"hello there", &mut w)
        );

        // Dropping a second store with another dim/model must not disturb `store`.
        {
            let other = Store::open(None, false, 8).unwrap();
            other.embed(b"hello there", &mut w).unwrap();
        }
        set_embedder(Some(hashed_embedder_model(16, MODEL_SENTENCE)));
        store.embed(b"hello there", &mut v).unwrap();
        drop(store);
        set_embedder(None);
    }

    #[test]
    fn semantic_bounded_search_matches_full_sort_with_ties_and_commit_releases_content_lock() {
        let _g = serial();
        const DIM: usize = 4;
        let store = Store::open(None, false, DIM).unwrap();
        // Equal scores should tie-break by ascending path_hash.
        store.put(30, 1, &[1.0, 0.0, 0.0, 0.0]);
        store.put(10, 2, &[1.0, 0.0, 0.0, 0.0]);
        store.put(20, 3, &[1.0, 0.0, 0.0, 0.0]);
        store.put(40, 4, &[0.5, 0.0, 0.0, 0.0]);
        store.put(50, 5, &[0.0, 1.0, 0.0, 0.0]);

        let q = [1.0, 0.0, 0.0, 0.0];
        let mut hits = Vec::new();
        store.search(&q, 2, 0.1, &mut hits).unwrap();
        assert_eq!(
            hits.iter().map(|h| h.path_hash).collect::<Vec<_>>(),
            vec![10, 20]
        );
        let mut all = Vec::new();
        store.search(&q, 10, 0.1, &mut all).unwrap();
        assert_eq!(
            all.iter().map(|h| h.path_hash).collect::<Vec<_>>(),
            vec![10, 20, 30, 40]
        );

        // Bug 4 proof: content::Store::commit_batch_options calls semantic outside conn lock.
        let content = Arc::new(crate::content::Store::open(None, false, 0).unwrap());
        let content_probe = Arc::clone(&content);
        set_embedder(Some(Embedder {
            call: Arc::new(move |text, out| {
                assert!(
                    content_probe.conn.try_lock().is_ok(),
                    "content.conn lock must NOT be held during semantic embedding"
                );
                hashed_embed(text, out)
            }),
            dim: DIM,
            model_id: 0,
        }));
        content
            .commit_batch(
                &[],
                &[crate::content::PreparedBody {
                    path: b"/tmp/doc.txt",
                    mtime_ns: 1,
                    size: 5,
                    file_id: 1,
                    text: b"hello",
                    existed: false,
                    extracted: None,
                }],
                Some(&store),
                |_| {},
            )
            .unwrap();
        set_embedder(None);
    }

    #[test]
    fn semantic_contains_tracks_known_and_empty_bodies_in_memory() {
        let _g = serial();
        const DIM: usize = 16;
        set_embedder(Some(hashed_embedder(DIM)));
        let tmp = tempfile::tempdir().unwrap();
        {
            let store = Store::open(Some(tmp.path()), true, DIM).unwrap();
            assert!(!store.contains(42));
            store.note_body(42, 1, b"quarterly revenue summary");
            assert!(store.contains(42));
            // Empty / whitespace bodies drop vectors from SQLite yet remain marked
            // processed in memory so unchanged empty files are not re-queued on scans.
            store.note_body(99, 2, b"   \n\t ");
            assert_eq!(store.vector_count(), 1);
            assert!(store.contains(99));
            store.forget(99);
            assert!(!store.contains(99));
        }
        let reopened = Store::open(Some(tmp.path()), true, DIM).unwrap();
        assert!(reopened.contains(42));
        assert!(!reopened.contains(99));
        reopened.forget(42);
        assert!(!reopened.contains(42));
        drop(reopened);
        set_embedder(None);
    }
}
