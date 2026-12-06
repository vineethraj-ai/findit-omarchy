//! `engine/src/search.zig`: query pipeline.

pub use findit_core::score::Span;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[repr(C)]
pub struct Hit {
    pub file_id: u32,
    pub score: u16,
    pub flags: u16,
    pub path_off: u32,
    pub path_len: u32,
    pub basename_off: u32,
    pub basename_len: u32,
    pub size: u64,
    pub mtime_ns: i64,
    pub kind: u32,
    pub file_flags: u32,
    pub match_mask: u32,
    pub spans_off: u32,
    pub spans_len: u32,
    pub repo_id: u32,
}

#[derive(Debug, Clone, Default)]
pub struct SearchResult {
    pub items: Vec<Hit>,
    pub path_blob: Vec<u8>,
    pub spans: Vec<Span>,
    pub elapsed_ns: u64,
    pub snapshot_gen: u64,
    pub candidates: usize,
    pub scored: usize,
    pub atom_count: u32,
    pub filter_error: u32,
}

impl SearchResult {
    pub fn path(&self, i: usize) -> &[u8] {
        let hit = &self.items[i];
        &self.path_blob[hit.path_off as usize..(hit.path_off + hit.path_len) as usize]
    }

    pub fn basename(&self, i: usize) -> &[u8] {
        let hit = &self.items[i];
        let off = (hit.path_off + hit.basename_off) as usize;
        &self.path_blob[off..off + hit.basename_len as usize]
    }

    pub fn spans_of(&self, i: usize) -> &[Span] {
        let hit = &self.items[i];
        &self.spans[hit.spans_off as usize..(hit.spans_off + hit.spans_len) as usize]
    }
}

use crate::engine::{Engine, Shared};
use findit_core::{
    index::{Index, IntSet, Reader, Record},
    query::{self, Query},
    score,
};
use std::collections::{HashMap, HashSet};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// Copyable, lock-free cancellation shared by all scoring threads. A query's
/// monotonic cutoff never resets, so partial work can always be discarded by
/// Engine after the scratch owner has been restored.
#[derive(Clone, Copy)]
pub(crate) struct Cancellation<'a> {
    before: Option<&'a std::sync::atomic::AtomicU64>,
    sqlite_cutoff: Option<&'a std::sync::Arc<std::sync::atomic::AtomicU64>>,
    query_id: u64,
}
impl<'a> Cancellation<'a> {
    pub(crate) fn new(before: &'a std::sync::atomic::AtomicU64, query_id: u64) -> Self {
        Self {
            before: (query_id != u64::MAX).then_some(before),
            sqlite_cutoff: None,
            query_id,
        }
    }
    pub(crate) fn for_engine_query(
        cutoff: &'a std::sync::Arc<std::sync::atomic::AtomicU64>,
        query_id: u64,
    ) -> Self {
        Self {
            sqlite_cutoff: (query_id != u64::MAX).then_some(cutoff),
            ..Self::new(cutoff, query_id)
        }
    }
    /// The SQLite callback owns its cutoff until its statement has finished.
    pub(crate) fn sqlite_progress(self) -> Option<Box<dyn Fn() -> bool + Send>> {
        let cutoff = self.sqlite_cutoff?.clone();
        let id = self.query_id;
        Some(Box::new(move || {
            id < cutoff.load(std::sync::atomic::Ordering::Acquire)
        }))
    }
    pub(crate) fn is_canceled(self) -> bool {
        self.before
            .is_some_and(|before| self.query_id < before.load(std::sync::atomic::Ordering::Acquire))
    }
    #[cfg(test)]
    const NEVER: Self = Self {
        before: None,
        sqlite_cutoff: None,
        query_id: u64::MAX,
    };
}

pub const RECENTS_OUT: usize = 30;
pub const PARALLEL_MIN: usize = 1500;
pub const SCORE_THREADS_MAX: usize = 4;
pub const SEM_MIN_SCORE: f32 = 0.2;
const RECENCY_WINDOW_NS: f64 = 30.0 * 24.0 * 3600.0 * 1e9;
const HIT_BASENAME_MATCH: u16 = 1;
const HIT_PATH_MATCH: u16 = 1 << 1;
const HIT_RECENT: u16 = 1 << 2;
const HIT_ACRONYM: u16 = 1 << 3;
const HIT_RENAMED: u16 = 1 << 5;
const HIT_CONTENT: u16 = 1 << 6;
const HIT_REPO_ACTIVE: u16 = 1 << 7;

#[derive(Clone, Default)]
struct Scored {
    id: u32,
    final_score: f32,
    path_len: u32,
    base_len: u32,
    score: u16,
    flags: u16,
    rank: u32,
    tier: u8,
    mask: u32,
    spans_off: u32,
    spans_len: u32,
}

fn less_scored(a: &Scored, b: &Scored) -> std::cmp::Ordering {
    a.tier
        .cmp(&b.tier)
        .then_with(|| b.rank.cmp(&a.rank))
        .then_with(|| b.score.cmp(&a.score))
        .then_with(|| a.path_len.cmp(&b.path_len))
        .then_with(|| a.id.cmp(&b.id))
}

/// One name order for the engine and the app: ASCII case-insensitive, with
/// runs of ASCII digits compared by numeric value. `localizedStandardCompare`
/// adds locale collation the engine cannot reproduce without ICU, so the
/// overlay mirrors *this* function instead of choosing its own order. The
/// order decides which matches survive the result limit, not just how the
/// visible rows are arranged, so the two surfaces must agree.
fn cmp_names(a: &[u8], b: &[u8]) -> std::cmp::Ordering {
    let (mut i, mut j) = (0usize, 0usize);
    while i < a.len() && j < b.len() {
        let (x, y) = (a[i], b[j]);
        if x.is_ascii_digit() && y.is_ascii_digit() {
            let (x_end, y_end) = (digit_run_end(a, i), digit_run_end(b, j));
            let (x_sig, y_sig) = (
                strip_leading_zeros(&a[i..x_end]),
                strip_leading_zeros(&b[j..y_end]),
            );
            let ord = x_sig.len().cmp(&y_sig.len()).then_with(|| x_sig.cmp(y_sig));
            if ord != std::cmp::Ordering::Equal {
                return ord;
            }
            i = x_end;
            j = y_end;
            continue;
        }
        let ord = x.to_ascii_lowercase().cmp(&y.to_ascii_lowercase());
        if ord != std::cmp::Ordering::Equal {
            return ord;
        }
        i += 1;
        j += 1;
    }
    // Compare the *normalized* sequences to the end. Only then may raw spelling
    // decide. Falling back to raw byte length first is not a total order:
    // "a0001" and "a00001a" tie on the numeric run, so raw length decided
    // against a third name that continues with an ordinary character, which
    // produced the cycle a0001 < a00001a < a1z < a0001.
    match (i < a.len(), j < b.len()) {
        // Both exhausted: same normalized sequence, so raw spelling decides.
        (false, false) => a.cmp(b),
        // A name that ends where the other continues comes first.
        (false, true) => std::cmp::Ordering::Less,
        (true, false) => std::cmp::Ordering::Greater,
        (true, true) => std::cmp::Ordering::Equal,
    }
}

fn digit_run_end(bytes: &[u8], start: usize) -> usize {
    let mut end = start;
    while end < bytes.len() && bytes[end].is_ascii_digit() {
        end += 1;
    }
    end
}

fn strip_leading_zeros(run: &[u8]) -> &[u8] {
    let zeros = run.iter().take_while(|&&byte| byte == b'0').count();
    &run[zeros..]
}

/// Explicit result order from a `sort:` token. Unknown values and a negated
/// `sort:` keep relevance; the value is compared case-insensitively so
/// `sort:NAME` means the same thing in the engine and in the app.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SortOrder {
    Name,
    Modified,
    Size,
}

impl SortOrder {
    fn from_query(q: &Query) -> Option<SortOrder> {
        q.filter_list().iter().find_map(|f| match &f.kind {
            query::FilterKind::Sort(s) if !f.neg => {
                let value = q.slice(*s);
                if value.eq_ignore_ascii_case(b"name") {
                    Some(SortOrder::Name)
                } else if value.eq_ignore_ascii_case(b"modified")
                    || value.eq_ignore_ascii_case(b"mtime")
                {
                    Some(SortOrder::Modified)
                } else if value.eq_ignore_ascii_case(b"size") {
                    Some(SortOrder::Size)
                } else {
                    None
                }
            }
            _ => None,
        })
    }
}

/// Total order for one record pair: the requested key, then insert id so equal
/// keys stay deterministic.
fn order_records(sh: &Shared, a: u32, b: u32, order: SortOrder) -> std::cmp::Ordering {
    let ord = match order {
        SortOrder::Name => cmp_names(sh.index.name_of(a), sh.index.name_of(b)),
        SortOrder::Modified => {
            let am = sh.index.get(a).map(|r| r.mtime_ns).unwrap_or(i64::MIN);
            let bm = sh.index.get(b).map(|r| r.mtime_ns).unwrap_or(i64::MIN);
            bm.cmp(&am)
        }
        SortOrder::Size => {
            let asz = sh.index.get(a).map(|r| r.size).unwrap_or(0);
            let bsz = sh.index.get(b).map(|r| r.size).unwrap_or(0);
            bsz.cmp(&asz)
        }
    };
    ord.then_with(|| a.cmp(&b))
}

/// Sort a candidate id list by the requested order, so the *requested* window
/// is chosen instead of a relevance window that would then be reordered.
fn sort_ids(sh: &Shared, ids: &mut [u32], order: SortOrder) {
    ids.sort_by(|&a, &b| order_records(sh, a, b, order));
}

/// `sort:` orders every match before the result limit truncates the list. The
/// UI re-sorts loaded rows with the same keys, so the token is meaningful in
/// saved searches and the CLI too.
fn sort_rows(sh: &Shared, rows: &mut [Scored], order: SortOrder) {
    rows.sort_by(|a, b| order_records(sh, a.id, b.id, order));
}

fn now_ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

/// Substring test. `memmem` is SIMD-accelerated; the per-position slice
/// comparison it replaces dominated `path:` filtering (Zig uses `indexOf`).
fn contains(hay: &[u8], needle: &[u8]) -> bool {
    needle.is_empty() || memchr::memmem::find(hay, needle).is_some()
}

fn neg_drops(hay: &score::Haystack, q: &Query) -> bool {
    q.negated_iter().iter().any(|a| {
        let text = q.atom_text(a);
        contains(hay.base(), text) || (!a.exact && text.len() >= 3 && contains(hay.fpath(), text))
    })
}

fn base_raw(idx: &Index, id: u32) -> &[u8] {
    let name = idx.name_of(id);
    if idx.get(id).is_some_and(|r| r.parent_id == 0) {
        score::path_basename(name)
    } else {
        name
    }
}

fn fill_hay(idx: &Index, id: u32, hay: &mut score::Haystack, path: &[u8]) {
    let rd = idx.reader();
    let r = rd.get(id).expect("live search record");
    let base = if r.parent_id == 0 {
        score::path_basename(path)
    } else {
        rd.name(&r)
    };
    let parent = rd
        .get(r.parent_id)
        .map(|p| {
            let name = rd.name(&p);
            if p.parent_id == 0 {
                score::path_basename(name)
            } else {
                name
            }
        })
        .unwrap_or(b"");
    hay.build_from_parts(base, parent, path);
}

/// Full path of `id`, never empty for a live record. Paths longer than the
/// caller's stack buffer (deep trees exceed PATH_MAX; the walk reaches them
/// with relative opens, M2-108) are built on the heap instead of collapsing to
/// an empty path.
fn full_path<'a>(idx: &Index, id: u32, buf: &'a mut [u8]) -> std::borrow::Cow<'a, [u8]> {
    match idx.write_path(id, buf).map(<[u8]>::len) {
        Ok(n) => std::borrow::Cow::Borrowed(&buf[..n]),
        Err(_) => std::borrow::Cow::Owned(idx.path_alloc(id).unwrap_or_default()),
    }
}

fn build_hay(idx: &Index, id: u32) -> Option<score::Haystack> {
    let mut hay = score::Haystack::default();
    let mut pbuf = [0; 1024];
    build_hay_in(idx, id, &mut hay, &mut pbuf)?;
    Some(hay)
}

/// [`build_hay`] into caller buffers, for loops: a fresh haystack and path
/// buffer zero 3 KiB per record (`search.zig` reuses one `Hay` per scan).
fn build_hay_in<'h>(
    idx: &Index,
    id: u32,
    hay: &'h mut score::Haystack,
    pbuf: &mut [u8; 1024],
) -> Option<&'h score::Haystack> {
    idx.get(id)?;
    let path = full_path(idx, id, pbuf);
    let path: &[u8] = &path;
    fill_hay(idx, id, hay, path);
    Some(hay)
}

fn recent_ids(sh: &Shared) -> Vec<u32> {
    let mut ids = Vec::with_capacity(sh.opened.len() + sh.index.recent_list().len());
    for id in sh
        .opened
        .iter()
        .map(|o| o.id)
        .chain(sh.index.recent_list().iter().map(|r| r.id))
    {
        if id != 0 && !ids.contains(&id) {
            ids.push(id);
        }
    }
    ids
}

#[cfg(test)]
fn score_rows(idx: &Index, q: &Query, ids: &[u32], now: i64) -> (Vec<Scored>, Vec<Span>) {
    score_rows_cancellable(idx, q, ids, now, Cancellation::NEVER)
}

/// Score a candidate list, in parallel above [`PARALLEL_MIN`]. Rows come back
/// in candidate order; callers re-order them afterwards.
fn score_candidates(
    idx: &Index,
    q: &Query,
    ids: &[u32],
    now: i64,
    cancel: Cancellation<'_>,
) -> (Vec<Scored>, Vec<Span>) {
    let nthreads = if ids.len() >= PARALLEL_MIN {
        std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(1)
            .min(SCORE_THREADS_MAX)
    } else {
        1
    };
    if nthreads == 1 {
        return score_rows_cancellable(idx, q, ids, now, cancel);
    }
    std::thread::scope(|scope| {
        let mut jobs = Vec::with_capacity(nthreads - 1);
        for t in 1..nthreads {
            let chunk = &ids[ids.len() * t / nthreads..ids.len() * (t + 1) / nthreads];
            let job = std::thread::Builder::new()
                .stack_size(256 * 1024)
                .spawn_scoped(scope, move || {
                    score_rows_cancellable(idx, q, chunk, now, cancel)
                });
            jobs.push(match job {
                Ok(handle) => Ok(handle),
                Err(_) => Err(score_rows_cancellable(idx, q, chunk, now, cancel)),
            });
        }
        let (mut rows, mut spans) =
            score_rows_cancellable(idx, q, &ids[..ids.len() / nthreads], now, cancel);
        for job in jobs {
            let (mut next, next_spans) = match job {
                Ok(handle) => handle.join().expect("search scorer panicked"),
                Err(inline) => inline,
            };
            for row in &mut next {
                row.spans_off += spans.len() as u32;
            }
            spans.extend(next_spans);
            rows.extend(next);
        }
        (rows, spans)
    })
}

/// Exact result window for an explicit `sort:`. `cands` is already ordered by
/// the requested key, so consuming it in order and stopping once `want`
/// candidates have matched returns exactly the ordered window: every unscored
/// candidate sorts at or after every scored one. Batches bound the work a
/// window needs while still using the parallel scorer.
fn score_ordered_window(
    idx: &Index,
    q: &Query,
    cands: &[u32],
    now: i64,
    cancel: Cancellation<'_>,
    want: usize,
) -> (Vec<Scored>, Vec<Span>) {
    let batch = want.max(PARALLEL_MIN);
    let mut rows = Vec::with_capacity(want.min(cands.len()));
    let mut spans = Vec::new();
    let mut start = 0;
    while start < cands.len() && rows.len() < want {
        if cancel.is_canceled() {
            break;
        }
        let end = (start + batch).min(cands.len());
        let (mut next, next_spans) = score_candidates(idx, q, &cands[start..end], now, cancel);
        for row in &mut next {
            row.spans_off += spans.len() as u32;
        }
        spans.extend(next_spans);
        rows.extend(next);
        start = end;
    }
    (rows, spans)
}

fn score_rows_cancellable(
    idx: &Index,
    q: &Query,
    ids: &[u32],
    now: i64,
    cancel: Cancellation<'_>,
) -> (Vec<Scored>, Vec<Span>) {
    let mut rows = Vec::with_capacity(ids.len());
    let mut spans = Vec::new();
    let mut scratch = score::Scratch::default();
    let mut hay = score::Haystack::default();
    let mut matched = score::MatchOut::default();
    let mut pbuf = [0; 1024];
    let legacy_sw_max = score::sw_max(q.needle().len(), q.n) as f32;
    for (visited, &id) in ids.iter().enumerate() {
        if visited.is_multiple_of(256) && cancel.is_canceled() {
            return (rows, spans);
        }
        let Some(r) = idx.get(id) else { continue };
        let path = full_path(idx, id, &mut pbuf);
        let path: &[u8] = &path;
        fill_hay(idx, id, &mut hay, path);
        let base = if r.parent_id == 0 {
            score::path_basename(path)
        } else {
            idx.name_of(id)
        };
        let scored = if q.is_or() {
            best_or_score(&mut scratch, &hay, base, q)
        } else if score::match_atoms(&hay, base, q, &mut matched) {
            let mut sw = score::smith_waterman(&mut scratch, q.needle(), hay.hay());
            let exact = hay.base() == q.needle() || score::stem_of(hay.base()) == q.needle();
            let prefix = exact || hay.base().starts_with(q.needle());
            if exact {
                sw += score::EXACT_BONUS;
            }
            let sw_norm = (sw as f32 / legacy_sw_max).min(1.0);
            Some((sw_norm, exact, prefix, matched.clone()))
        } else {
            None
        };
        let Some((sw_norm, exact, prefix, matched)) = scored else {
            continue;
        };
        let age = (now as i128 - r.mtime_ns as i128).max(0) as f64;
        let recency = (1.0 - age / RECENCY_WINDOW_NS).clamp(0.0, 1.0) as f32;
        let final_score = sw_norm
            + 0.35 * u8::from(exact) as f32
            + 0.20 * u8::from(prefix) as f32
            + 0.2 * recency;
        let mut flags = if matched.all_in_base {
            HIT_BASENAME_MATCH
        } else {
            HIT_PATH_MATCH
        };
        if matched.acronym {
            flags |= HIT_ACRONYM;
        }
        rows.push(Scored {
            id,
            final_score,
            path_len: path.len() as u32,
            base_len: base.len() as u32,
            flags,
            tier: score::match_tier(exact, prefix, matched.all_in_base, matched.acronym),
            mask: matched.mask,
            spans_off: spans.len() as u32,
            spans_len: matched.spans.len() as u32,
            ..Scored::default()
        });
        spans.extend_from_slice(&matched.spans);
    }
    (rows, spans)
}

/// Best matching OR branch: the branch whose needle produces the strongest
/// normalized Smith–Waterman score. Every branch is evaluated because a row can
/// match more than one ("report invoice" matches both `report` and `invoice`),
/// and the deterministic best branch decides its spans and flags.
fn best_or_score(
    scratch: &mut score::Scratch,
    hay: &score::Haystack,
    base: &[u8],
    q: &Query,
) -> Option<(f32, bool, bool, score::MatchOut)> {
    let mut best: Option<(f32, bool, bool, score::MatchOut)> = None;
    let mut candidate = score::MatchOut::default();
    for group in q.groups() {
        if !score::match_atoms_group(hay, base, q, group, &mut candidate) {
            continue;
        }
        let needle = q.group_needle(group);
        if needle.is_empty() {
            continue;
        }
        let sw_max = score::sw_max(needle.len(), group.atom_len as usize) as f32;
        let mut sw = score::smith_waterman(scratch, needle, hay.hay());
        let exact = hay.base() == needle || score::stem_of(hay.base()) == needle;
        let prefix = exact || hay.base().starts_with(needle);
        if exact {
            sw += score::EXACT_BONUS;
        }
        let sw_norm = (sw as f32 / sw_max).min(1.0);
        let better = match &best {
            None => true,
            Some((best_norm, best_exact, _, _)) => {
                let score = sw_norm + 0.35 * u8::from(exact) as f32;
                let best_score = *best_norm + 0.35 * u8::from(*best_exact) as f32;
                score > best_score
            }
        };
        if better {
            let mut chosen = candidate.clone();
            // Explainability and the UI label spans by the query-wide atom
            // index; a branch's local index would name the wrong atom.
            let offset = group.atom_start;
            for span in &mut chosen.spans {
                span.atom = span.atom.saturating_add(offset);
            }
            best = Some((sw_norm, exact, prefix, chosen));
        }
    }
    best
}

fn build_hits(sh: &Shared, top: &[Scored], all_spans: &[Span]) -> SearchResult {
    let mut result = SearchResult {
        items: Vec::with_capacity(top.len()),
        spans: Vec::with_capacity(top.iter().map(|r| r.spans_len as usize).sum()),
        snapshot_gen: 1,
        ..SearchResult::default()
    };
    let mut pbuf = [0; 1024];
    for row in top {
        let Some(r) = sh.index.get(row.id) else {
            result.items.push(Hit::default());
            continue;
        };
        let path = full_path(&sh.index, row.id, &mut pbuf);
        let path: &[u8] = &path;
        let base_len = row.base_len.min(path.len() as u32);
        let spans_off = result.spans.len() as u32;
        let start = row.spans_off as usize;
        result
            .spans
            .extend_from_slice(&all_spans[start..start + row.spans_len as usize]);
        result.items.push(Hit {
            file_id: row.id,
            score: row.score,
            flags: row.flags
                | if r.repo_id != 0 && r.repo_id == sh.repo.cached_active {
                    HIT_REPO_ACTIVE
                } else {
                    0
                },
            path_off: result.path_blob.len() as u32,
            path_len: path.len() as u32,
            basename_off: path.len() as u32 - base_len,
            basename_len: base_len,
            size: r.size,
            mtime_ns: r.mtime_ns,
            kind: r.kind as u32,
            file_flags: r.flags as u32 | crate::volumes::offline_flag(sh, row.id),
            match_mask: row.mask,
            spans_off,
            spans_len: row.spans_len,
            repo_id: r.repo_id,
        });
        result.path_blob.extend_from_slice(path);
    }
    result
}

fn recents(sh: &Shared, ctx: &mut FilterCtx) -> SearchResult {
    let ids = recent_ids(sh);
    let mut rows = Vec::with_capacity(RECENTS_OUT);
    let mut pbuf = [0; 1024];
    let rd = sh.index.reader();
    for &id in &ids {
        if rows.len() == RECENTS_OUT {
            break;
        }
        let Some(r) = rd.get(id) else { continue };
        if ctx.active && !ctx.pass(sh, &rd, id, &r) {
            continue;
        }
        let path = full_path(&sh.index, id, &mut pbuf);
        let path: &[u8] = &path;
        rows.push(Scored {
            id,
            path_len: path.len() as u32,
            base_len: base_raw(&sh.index, id).len() as u32,
            score: (1000 - rows.len() * 20) as u16,
            flags: HIT_RECENT,
            ..Scored::default()
        });
    }
    let mut result = build_hits(sh, &rows, &[]);
    result.candidates = ids.len();
    result.scored = rows.len();
    result
}

pub(crate) fn run(
    e: &Engine,
    sh: &mut Shared,
    raw: &[u8],
    cancel: Cancellation<'_>,
) -> SearchResult {
    // The shared mutex serializes searches. Move only the owning pointer, never
    // the query or inline regex programs; early result paths restore it here.
    let mut scratch = sh.search_scratch.take().expect("serialized search scratch");
    let result = run_with_scratch(e, sh, raw, &mut scratch, cancel);
    sh.search_scratch = Some(scratch);
    result
}

fn run_with_scratch(
    e: &Engine,
    sh: &mut Shared,
    raw: &[u8],
    scratch: &mut SearchScratch,
    cancel: Cancellation<'_>,
) -> SearchResult {
    let timer = Instant::now();
    let now = now_ns();
    let SearchScratch {
        q,
        filters,
        recent_set,
        ext_cache,
    } = scratch;
    // Only initialized prefixes are readable. Parsing overwrites them in their
    // permanent storage; stale atom/filter/buffer tails are never consulted.
    q.used = 0;
    q.n = 0;
    q.n_neg = 0;
    q.n_filters = 0;
    q.filter_error = 0;
    q.needle_len = 0;
    q.has_multi = false;
    q.n_groups = 0;
    q.boolean = false;
    q.groups = [query::Group::default(); query::MAX_GROUPS];
    // Each dm: day boundary uses the offset in effect at that instant (L-11).
    q.parse_zoned(raw, now, &mut findit_sys::local_gmtoff_s);
    // Maintenance rebuilds dirty recents in bounded writer segments. Queries
    // use the published list; idle guarantees that the rebuild has completed.
    e.resolve_opened(sh);
    recent_set.clear();
    recent_set.extend(recent_ids(sh));
    sh.repo.active_repo(&sh.index, findit_core::repo::now_ms());
    let mut ctx = FilterCtx {
        q,
        active: false,
        has_content: false,
        has_sem: false,
        recent_set,
        scratch: filters,
    };
    if ctx.q.n_filters != 0
        || sh.extra.scope.is_some()
        || sh.extra.request_scopes.is_some()
        || crate::volumes::offline_count(sh) > 0
    {
        ctx.initialize(sh, cancel);
    }
    if ctx.q.n == 0 {
        let pre = if ctx.q.filters_only() {
            prefilter(&sh.index, pattern_literal(ctx.q))
        } else {
            None
        };
        let mut result = if ctx.has_content {
            content_scan(e, sh, &mut ctx, recent_set, cancel)
        } else if ctx.has_sem {
            semantic_scan(e, sh, &mut ctx, recent_set, cancel)
        } else if ctx.q.filters_only() {
            filter_scan(e, sh, &mut ctx, recent_set, ext_cache, pre.as_deref(), cancel)
        } else {
            recents(sh, &mut ctx)
        };
        result.elapsed_ns = timer.elapsed().as_nanos() as u64;
        result.filter_error = ctx.q.filter_error;
        return result;
    }
    let mut cands = if ctx.q.is_or() {
        let mut ids = candidates_or(&sh.index, ctx.q);
        let has_short = ctx.q.positive_iter().iter().any(|a| a.text.len < 2);
        if has_short {
            ids.extend(recent_ids(sh));
            ids.sort_unstable();
            ids.dedup();
        }
        ids
    } else if !ctx.q.has_multi {
        let mut ids = recent_ids(sh);
        ids.retain(|&id| {
            let Some(hay) = build_hay(&sh.index, id) else {
                return false;
            };
            if ctx.q.n == 1 {
                hay.base().starts_with(ctx.q.atom_text(&ctx.q.atoms[0]))
            } else {
                contains_all(&hay, ctx.q)
            }
        });
        ids
    } else {
        let mut ids = candidates(&sh.index, ctx.q);
        if ctx.q.positive_iter().iter().any(|a| a.text.len == 1) {
            let mut buf = [0; score::MAX_HAY];
            ids.retain(|&id| {
                if sh.index.get(id).is_none() {
                    return false;
                }
                let base = findit_core::text::fold::fold(&mut buf, base_raw(&sh.index, id));
                ctx.q
                    .positive_iter()
                    .iter()
                    .all(|a| a.text.len != 1 || base.contains(&ctx.q.atom_text(a)[0]))
            });
        }
        ids
    };
    if ctx.active {
        let rd = sh.index.reader();
        cands.retain(|&id| rd.get(id).is_some_and(|r| ctx.pass(sh, &rd, id, &r)));
    }
    if cancel.is_canceled() {
        return SearchResult::default();
    }
    let n_cands = cands.len();
    let requested_sort = SortOrder::from_query(ctx.q);
    if let Some(order) = requested_sort {
        // An explicit order selects its own window, so the candidate list is
        // ordered before any scoring: `sort:name` must see the lexically first
        // candidates, not a relevance shortlist that dropped them. Nothing is
        // truncated here — a candidate is only a *possible* match until the
        // scorer has applied every atom, negation and Boolean branch.
        sort_ids(sh, &mut cands, order);
    } else if cands.len() > e.shortlist_max as usize {
        if ctx.q.is_or() {
            prerank_or(&sh.index, &mut cands, ctx.q, e.shortlist_max as usize);
        } else {
            prerank(&sh.index, &mut cands, ctx.q, e.shortlist_max as usize);
        }
    }
    let want = max_results(e, sh);
    // L-07: rank recency against the hour-stepped clock (score::recency_clock).
    let rank_now = score::recency_clock(now);
    let (mut rows, all_spans) = match requested_sort {
        // Ordered candidates are consumed in batches until the requested
        // window holds that many *matches*. An excluded candidate, or one that
        // fails final atom/branch matching, never consumes a result slot.
        Some(_) => score_ordered_window(&sh.index, ctx.q, &cands, rank_now, cancel, want),
        None => score_candidates(&sh.index, ctx.q, &cands, rank_now, cancel),
    };
    if cancel.is_canceled() {
        return SearchResult::default();
    }
    merge_old_names(e, sh, &mut ctx, &mut rows);
    let now_ms = findit_core::repo::now_ms();
    let active_repo = sh.repo.active_repo(&sh.index, now_ms);
    let mut pbuf = [0; 1024];
    for row in &mut rows {
        let Some(r) = sh.index.get(row.id) else {
            continue;
        };
        let mut final_score = row.final_score;
        if let Some(store) = &sh.frecency {
            let path = full_path(&sh.index, row.id, &mut pbuf);
            let path: &[u8] = &path;
            final_score += store.boost(findit_store::frecency::path_hash(path));
        }
        if r.repo_id != 0 {
            if r.repo_id == active_repo {
                final_score += findit_core::repo::ACTIVE_BOOST;
                row.flags |= HIT_REPO_ACTIVE;
            } else if sh.repo.touched_within(
                r.repo_id,
                now_ms,
                findit_core::repo::TOUCHED_WINDOW_MS,
            ) {
                final_score += findit_core::repo::TOUCHED_BOOST;
            }
        }
        row.final_score = final_score;
        row.rank = (final_score.max(0.0) / 1.75 * 1000.0) as u32;
        row.score = row.rank.min(1000) as u16;
        if row.tier == score::TIER_ACRONYM {
            row.rank = row.rank.min(score::ACRONYM_SCORE_CAP as u32);
            row.score = row.score.min(score::ACRONYM_SCORE_CAP);
        }
        if recent_set.contains(&row.id) {
            row.flags |= HIT_RECENT;
        }
        if ctx.has_content {
            row.flags |= HIT_CONTENT;
        }
    }
    if cancel.is_canceled() {
        return SearchResult::default();
    }
    if let Some(order) = requested_sort {
        sort_rows(sh, &mut rows, order);
    } else {
        rows.sort_by(less_scored);
    }
    let mut result = build_hits(sh, &rows[..rows.len().min(max_results(e, sh))], &all_spans);
    result.candidates = n_cands;
    result.scored = rows.len();
    result.atom_count = ctx.q.n as u32;
    result.filter_error = ctx.q.filter_error;
    result.elapsed_ns = timer.elapsed().as_nanos() as u64;
    result
}

#[cfg(test)]
mod scoring_tests {
    use super::*;
    use findit_core::index::Kind;

    #[test]
    fn root_hay_uses_stored_basename_and_no_parent() {
        let mut idx = Index::new();
        let root = idx.add_record(0, b"/outside/Project", Kind::Dir, 0, 0, 0);
        let file = idx.add_record(root, b"File.rs", Kind::File, 0, 0, 0);
        let root_hay = build_hay(&idx, root).unwrap();
        assert_eq!(root_hay.base(), b"project");
        assert!(root_hay.parent().is_empty());
        let file_hay = build_hay(&idx, file).unwrap();
        assert_eq!(file_hay.parent(), b"project");
    }

    #[test]
    fn score_order_preserves_tiers_and_quantized_ties() {
        let a = Scored {
            id: 1,
            tier: 0,
            rank: 1,
            path_len: 30,
            ..Scored::default()
        };
        let b = Scored {
            id: 2,
            tier: 1,
            rank: 5000,
            path_len: 10,
            ..Scored::default()
        };
        assert!(less_scored(&a, &b).is_lt());
        let b = Scored {
            id: 2,
            final_score: 999.0,
            path_len: 31,
            ..a.clone()
        };
        assert!(less_scored(&a, &b).is_lt());
    }

    #[test]
    fn or_query_matches_either_branch_and_excludes_other_files() {
        let mut idx = Index::new();
        let root = idx.add_record(0, b"/project", Kind::Dir, 0, 0, 0);
        let report = idx.add_record(root, b"report.txt", Kind::File, 0, 0, 0);
        let invoice = idx.add_record(root, b"invoice.txt", Kind::File, 0, 0, 0);
        let draft = idx.add_record(root, b"draft-report.txt", Kind::File, 0, 0, 0);
        let notes = idx.add_record(root, b"notes.txt", Kind::File, 0, 0, 0);
        for (id, name) in [
            (report, b"report.txt".as_slice()),
            (invoice, b"invoice.txt"),
            (draft, b"draft-report.txt"),
            (notes, b"notes.txt"),
        ] {
            idx.emit_own_keys(name);
            idx.flush_scratch(id);
        }
        let mut q = Query::default();
        q.parse(b"report OR invoice", 0, &mut || 0);
        let ids = candidates_or(&idx, &q);
        assert!(ids.contains(&report));
        assert!(ids.contains(&invoice));
        assert!(ids.contains(&draft));
        assert!(!ids.contains(&notes));
        let (rows, _) = score_rows(&idx, &q, &ids, 0);
        let found: Vec<u32> = rows.iter().map(|r| r.id).collect();
        assert!(found.contains(&report));
        assert!(found.contains(&invoice));
        assert!(found.contains(&draft));
        assert!(!found.contains(&notes));
    }

    #[test]
    fn or_branch_negation_does_not_leak_into_another_branch() {
        let mut idx = Index::new();
        let root = idx.add_record(0, b"/project", Kind::Dir, 0, 0, 0);
        let draft = idx.add_record(root, b"draft-report.txt", Kind::File, 0, 0, 0);
        let clean = idx.add_record(root, b"report.txt", Kind::File, 0, 0, 0);
        let invoice = idx.add_record(root, b"invoice.txt", Kind::File, 0, 0, 0);
        for (id, name) in [
            (draft, b"draft-report.txt".as_slice()),
            (clean, b"report.txt"),
            (invoice, b"invoice.txt"),
        ] {
            idx.emit_own_keys(name);
            idx.flush_scratch(id);
        }
        let mut q = Query::default();
        q.parse(b"report !draft OR invoice", 0, &mut || 0);
        let ids = candidates_or(&idx, &q);
        let (rows, _) = score_rows(&idx, &q, &ids, 0);
        let found: Vec<u32> = rows.iter().map(|r| r.id).collect();
        assert!(!found.contains(&draft));
        assert!(found.contains(&clean));
        assert!(found.contains(&invoice));
    }

    #[test]
    fn and_binds_tighter_than_or_in_scoring() {
        let mut idx = Index::new();
        let root = idx.add_record(0, b"/project", Kind::Dir, 0, 0, 0);
        let both = idx.add_record(root, b"quarterly-report.txt", Kind::File, 0, 0, 0);
        let report_only = idx.add_record(root, b"report.txt", Kind::File, 0, 0, 0);
        let invoice = idx.add_record(root, b"draft-invoice.txt", Kind::File, 0, 0, 0);
        let draft = idx.add_record(root, b"draft.txt", Kind::File, 0, 0, 0);
        for (id, name) in [
            (both, b"quarterly-report.txt".as_slice()),
            (report_only, b"report.txt"),
            (invoice, b"draft-invoice.txt"),
            (draft, b"draft.txt"),
        ] {
            idx.emit_own_keys(name);
            idx.flush_scratch(id);
        }
        let mut q = Query::default();
        q.parse(b"quarterly report OR draft invoice", 0, &mut || 0);
        let ids = candidates_or(&idx, &q);
        let (rows, _) = score_rows(&idx, &q, &ids, 0);
        let found: Vec<u32> = rows.iter().map(|r| r.id).collect();
        assert!(found.contains(&both));
        assert!(found.contains(&invoice));
        assert!(!found.contains(&report_only));
        assert!(!found.contains(&draft));
    }

    #[test]
    fn scoring_chunks_preserve_rows_and_spans() {
        let mut idx = Index::new();
        let root = idx.add_record(0, b"/project", Kind::Dir, 0, 0, 0);
        let ids: Vec<_> = [b"report.rs".as_slice(), b"report_old.rs", b"report.txt"]
            .iter()
            .map(|name| idx.add_record(root, name, Kind::File, 0, 0, 0))
            .collect();
        let mut q = Query::default();
        q.parse(b"report", 0, &mut || 0);
        let (whole, whole_spans) = score_rows(&idx, &q, &ids, 0);
        let (mut split, mut split_spans) = score_rows(&idx, &q, &ids[..1], 0);
        let (mut rest, rest_spans) = score_rows(&idx, &q, &ids[1..], 0);
        for row in &mut rest {
            row.spans_off += split_spans.len() as u32;
        }
        split.extend(rest);
        split_spans.extend(rest_spans);
        assert_eq!(whole_spans, split_spans);
        assert_eq!(whole.len(), split.len());
        for (a, b) in whole.iter().zip(&split) {
            assert_eq!(
                (
                    a.id,
                    a.final_score,
                    a.tier,
                    a.mask,
                    a.spans_off,
                    a.spans_len
                ),
                (
                    b.id,
                    b.final_score,
                    b.tier,
                    b.mask,
                    b.spans_off,
                    b.spans_len
                )
            );
        }
    }
}

// search.zig:154–172,398–969. Integrated into search.rs; shared imports are
// supplied by that module. The caller refreshes repo.cached_active before new().
const FILTER_PATH_BYTES: usize = 1024; // Zig std.fs.max_path_bytes on Darwin.
const FILTER_MAX_ANCHORS: usize = 16;

/// Result cap for the current search: a live-service request may ask for a
/// different cap than the app's configured `max_results` (M2-090).
fn max_results(e: &Engine, sh: &Shared) -> usize {
    sh.extra.request_max_results.unwrap_or(e.max_results) as usize
}

pub fn set_scope(e: &Engine, path: Option<&[u8]>) {
    let mut sh = e.shared.lock().unwrap();
    sh.extra.scope = path
        .map(strip_slash)
        .filter(|p| !p.is_empty())
        .map(<[u8]>::to_vec);
}

fn strip_slash(mut path: &[u8]) -> &[u8] {
    while path.len() > 1 && path.last() == Some(&b'/') {
        path = &path[..path.len() - 1];
    }
    path
}

pub(crate) struct SearchScratch {
    q: Query,
    filters: FilterScratch,
    recent_set: IntSet<u32>,
    ext_cache: ExtCache,
}

impl SearchScratch {
    pub(crate) fn clear_caches(&mut self) {
        self.ext_cache = ExtCache::default();
    }
}

impl Default for SearchScratch {
    fn default() -> Self {
        Self {
            q: Query::default(),
            filters: FilterScratch {
                content_order: Vec::new(),
                sem_order: Vec::new(),
                scope: None,
                in_anchors: std::array::from_fn(|_| Vec::new()),
                skip: [false; query::MAX_FILTERS],
                repo_ids: [0; query::MAX_FILTERS],
                pbuf: [0; FILTER_PATH_BYTES],
                fbuf: [0; FILTER_PATH_BYTES * 4],
                content_in: IntSet::default(),
                content_out: IntSet::default(),
                offline: Vec::new(),
                allow_offline: false,
                regexes: [None; query::MAX_FILTERS],
                tag_ids: [[0; query::MAX_TAG_TERMS]; query::MAX_FILTERS],
                tag_id_n: [0; query::MAX_FILTERS],
                regex_budget_warned: false,
                regex_budget: query::regex::SEARCH_STEP_CAP,
                sem_in: IntSet::default(),
                provenance_budget: PROVENANCE_READS_MAX,
                provenance_cache: None,
            },
            recent_set: IntSet::default(),
            ext_cache: ExtCache::default(),
        }
    }
}

struct FilterCtx<'a> {
    q: &'a mut Query,
    active: bool,
    has_content: bool,
    has_sem: bool,
    recent_set: &'a IntSet<u32>,
    scratch: &'a mut FilterScratch,
}

struct FilterScratch {
    content_order: Vec<u32>,
    sem_order: Vec<u32>,
    scope: Option<Vec<u32>>,
    in_anchors: [Vec<u32>; query::MAX_FILTERS],
    skip: [bool; query::MAX_FILTERS],
    repo_ids: [u32; query::MAX_FILTERS],
    pbuf: [u8; FILTER_PATH_BYTES],
    fbuf: [u8; FILTER_PATH_BYTES * 4],
    content_in: IntSet<u32>,
    content_out: IntSet<u32>,
    offline: Vec<u32>,
    allow_offline: bool,
    regexes: [Option<query::regex::Program>; query::MAX_FILTERS],
    tag_ids: [[u8; query::MAX_TAG_TERMS]; query::MAX_FILTERS],
    tag_id_n: [usize; query::MAX_FILTERS],
    regex_budget_warned: bool,
    regex_budget: usize,
    sem_in: IntSet<u32>,
    /// M2-047: live xattr reads left for `from:`/`origin:` in this query.
    provenance_budget: usize,
    provenance_cache: Option<(u32, findit_sys::provenance::Provenance)>,
}

/// `from:`/`origin:` read two extended attributes per tested record, after
/// every other filter has passed. Past this many records the filter reports
/// `filter_error` (incomplete) instead of silently dropping matches.
pub const PROVENANCE_READS_MAX: usize = 50_000;

impl<'a> FilterCtx<'a> {
    fn initialize(&mut self, sh: &Shared, cancel: Cancellation<'_>) {
        self.scratch.scope = None;
        self.scratch.offline.clear();
        self.scratch.allow_offline = false;
        self.scratch.skip[..self.q.n_filters].fill(false);
        self.scratch.regex_budget_warned = false;
        self.scratch.regex_budget = query::regex::SEARCH_STEP_CAP;
        self.scratch.provenance_budget = PROVENANCE_READS_MAX;
        self.scratch.provenance_cache = None;
        if self
            .q
            .filter_list()
            .iter()
            .any(|f| matches!(f.kind, query::FilterKind::Content(_)))
        {
            self.scratch.content_order.clear();
            self.scratch.content_in.clear();
            self.scratch.content_out.clear();
        }
        if self
            .q
            .filter_list()
            .iter()
            .any(|f| matches!(f.kind, query::FilterKind::Sem(_)))
        {
            self.scratch.sem_order.clear();
            self.scratch.sem_in.clear();
        }
        if let Some(scope) = &sh.extra.scope {
            self.scratch.scope = Some(resolve_anchor(sh, scope));
            self.active = true;
        }
        // M2-090: a live-service client's roots replace the app's UI scope for
        // that one request (the caller swapped them in under this lock). An
        // empty or unresolvable list matches nothing.
        if let Some(scopes) = &sh.extra.request_scopes {
            let mut anchors = Vec::new();
            for scope in scopes {
                anchors.extend(resolve_anchor(sh, scope));
            }
            anchors.sort_unstable();
            anchors.dedup();
            self.scratch.scope = Some(anchors);
            self.active = true;
        }
        if crate::volumes::offline_count(sh) > 0 {
            self.scratch.offline = crate::volumes::offline_root_ids(sh);
            self.active |= !self.scratch.offline.is_empty();
        }
        for i in 0..self.q.n_filters {
            let f = self.q.filters[i];
            self.active = true;
            match f.kind {
                query::FilterKind::In(raw) => {
                    let raw = self.q.slice(raw);
                    let (ok, anchors) = if raw == b"." {
                        match sh.repo.context_dir_id(&sh.index) {
                            Some(id) => (true, id.into_iter().collect()),
                            None => (false, Vec::new()),
                        }
                    } else {
                        resolve_anchors(sh, raw)
                    };
                    if !ok || anchors.is_empty() {
                        self.scratch.skip[i] = true;
                        self.q.set_error(f.raw_off as usize);
                    }
                    self.scratch.in_anchors[i] = anchors;
                }
                query::FilterKind::Repo(raw) => {
                    let raw = self.q.slice(raw);
                    if raw == b"." {
                        let active = sh.repo.cached_active;
                        self.scratch.repo_ids[i] = if active == 0 {
                            findit_core::repo::NO_REPO_MATCHES
                        } else {
                            active
                        };
                    } else {
                        let rid = sh.repo.find_by_name(&sh.index, raw);
                        if rid == 0 {
                            self.scratch.skip[i] = true;
                            self.q.set_error(f.raw_off as usize);
                        }
                        self.scratch.repo_ids[i] = rid;
                    }
                }
                query::FilterKind::On(name) => {
                    if let Some(mut ids) = crate::volumes::root_ids_named(sh, self.q.slice(name)) {
                        ids.truncate(FILTER_MAX_ANCHORS);
                        self.scratch.in_anchors[i] = ids;
                        if !f.neg {
                            self.scratch.allow_offline = true;
                        }
                    } else {
                        self.scratch.skip[i] = true;
                        self.q.set_error(f.raw_off as usize);
                    }
                }
                query::FilterKind::Is(query::IsFlag::Offline) if !f.neg => {
                    self.scratch.allow_offline = true;
                }
                query::FilterKind::Re(rt) => {
                    match query::regex::Program::compile(self.q.slice(rt.pattern)) {
                        Ok(program) => self.scratch.regexes[i] = Some(program),
                        Err(_) => {
                            self.scratch.skip[i] = true;
                            self.q.set_error(f.raw_off as usize);
                        }
                    }
                }
                query::FilterKind::Tag(list) => {
                    self.scratch.tag_id_n[i] = 0;
                    for name in &list.items[..list.n] {
                        let id = sh.tags.id_of(self.q.slice(*name));
                        if id != 0 {
                            let n = self.scratch.tag_id_n[i];
                            self.scratch.tag_ids[i][n] = id;
                            self.scratch.tag_id_n[i] += 1;
                        }
                    }
                }
                _ => {}
            }
        }
        // Zig's reverse-order defers resolve semantics before the streaming
        // positive-content predicate, which consults all the other filters.
        self.init_semantic(sh);
        if let Err(err) = self.init_content(sh, cancel) {
            crate::log_warn!("content filter failed: {err:?}");
            // A damaged store must not look like "no matches": mark it, and
            // report every content filter as unresolvable (M2-104 bug 2).
            if sh.content.as_ref().is_some_and(|ct| ct.note_error(&err)) {
                for i in 0..self.q.n_filters {
                    let f = self.q.filters[i];
                    if matches!(f.kind, query::FilterKind::Content(_)) {
                        self.scratch.skip[i] = true;
                        self.q.set_error(f.raw_off as usize);
                    }
                }
                self.has_content = false;
            }
        }
    }

    fn init_semantic(&mut self, sh: &Shared) {
        use findit_store::semantic;
        let mut first = true;
        for i in 0..self.q.n_filters {
            let f = self.q.filters[i];
            let query::FilterKind::Sem(text) = f.kind else {
                continue;
            };
            self.active = true;
            let Some(store) = &sh.semantic else {
                self.scratch.skip[i] = true;
                self.q.set_error(f.raw_off as usize);
                continue;
            };
            let Some(emb) = semantic::embedder() else {
                self.scratch.skip[i] = true;
                self.q.set_error(f.raw_off as usize);
                continue;
            };
            let mut qv = Vec::new();
            if qv.try_reserve_exact(emb.dim).is_err() {
                // Zig skips an embedding-allocation failure without setting an error.
                self.scratch.skip[i] = true;
                continue;
            }
            qv.resize(emb.dim, 0.0);
            if store.embed(self.q.slice(text), &mut qv).is_err() {
                self.scratch.skip[i] = true;
                self.q.set_error(f.raw_off as usize);
                continue;
            }
            let mut hits = Vec::new();
            if store
                .search(&qv, semantic::DEFAULT_TOP_K, SEM_MIN_SCORE, &mut hits)
                .is_err()
            {
                self.q.set_error(f.raw_off as usize);
                self.scratch.skip[i] = true;
                continue;
            }
            let hashes: HashSet<u64> = hits.iter().map(|h| h.path_hash).collect();
            let mut resolved = HashMap::new();
            let mut candidates = Vec::new();
            for hash in hashes {
                sh.index.ids_for_hash(hash, &mut candidates);
                for &id in &candidates {
                    #[cfg(debug_assertions)]
                    sh.semantic_resolution_visits
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(r) = sh.index.get(id) else { continue };
                    if r.parent_id == 0 {
                        continue;
                    }
                    let Ok(path) = sh.index.write_path(id, &mut self.scratch.pbuf) else {
                        continue;
                    };
                    if findit_core::index::path_hash(path) == hash {
                        // ids_for_hash is ascending, so the highest valid id wins.
                        resolved.insert(hash, id);
                    }
                }
            }
            // Deliberately one set for ALL sem: slots, including negated ones.
            // Only the first successfully resolved slot determines has_sem.
            if first {
                for hit in &hits {
                    if let Some(&id) = resolved.get(&hit.path_hash) {
                        self.scratch.sem_in.insert(id);
                        self.scratch.sem_order.push(id);
                    }
                }
                self.has_sem = !f.neg;
                first = false;
            } else {
                let keep: IntSet<u32> = hits
                    .iter()
                    .filter_map(|h| resolved.get(&h.path_hash).copied())
                    .filter(|id| self.scratch.sem_in.contains(id))
                    .collect();
                self.scratch.sem_in.clear();
                self.scratch.sem_in.extend(keep);
                self.scratch
                    .sem_order
                    .retain(|id| self.scratch.sem_in.contains(id));
            }
        }
    }

    fn init_content(
        &mut self,
        sh: &Shared,
        cancel: Cancellation<'_>,
    ) -> Result<(), findit_store::content::ContentError> {
        use findit_store::content;
        let mut pos = [query::ContentTerm::default(); query::MAX_FILTERS];
        let mut neg = [query::ContentTerm::default(); query::MAX_FILTERS];
        let (mut np, mut nn) = (0, 0);
        for i in 0..self.q.n_filters {
            let f = self.q.filters[i];
            let query::FilterKind::Content(term) = f.kind else {
                continue;
            };
            self.active = true;
            if sh.content.is_none() {
                self.scratch.skip[i] = true;
                self.q.set_error(f.raw_off as usize);
                continue;
            }
            if f.neg {
                neg[nn] = term;
                nn += 1;
            } else {
                pos[np] = term;
                np += 1;
            }
        }
        let Some(ct) = &sh.content else { return Ok(()) };
        if nn > 0 {
            let mut terms: [&[u8]; query::MAX_FILTERS] = [&[]; query::MAX_FILTERS];
            for (out, term) in terms.iter_mut().zip(&neg[..nn]) {
                *out = self.q.slice(term.text);
            }
            match ct.match_ids(
                &sh.index,
                &terms[..nn],
                false,
                content::NEGATED_LIMIT,
                |_| true,
                cancel,
            ) {
                Ok(ids) => self.scratch.content_out.extend(ids),
                Err(content::ContentError::BadQuery) => self.skip_content(true),
                Err(err) => return Err(err),
            }
        }
        if np > 0 {
            self.has_content = true;
            let limit = if self.q.n == 0 {
                content::FILTERS_ONLY_LIMIT
            } else {
                content::WITH_ATOMS_LIMIT
            };
            // The predicate mutates the query's regex error state. Keep the
            // term bytes independent without allocating one string per term.
            let mut text = [0; query::RAW_CAP * 4];
            let mut used = 0;
            let mut ranges = [(0, 0); query::MAX_FILTERS];
            for (range, term) in ranges.iter_mut().zip(&pos[..np]) {
                let bytes = self.q.slice(term.text);
                text[used..used + bytes.len()].copy_from_slice(bytes);
                *range = (used, used + bytes.len());
                used += bytes.len();
            }
            let mut terms: [&[u8]; query::MAX_FILTERS] = [&[]; query::MAX_FILTERS];
            for (term, &(start, end)) in terms.iter_mut().zip(&ranges[..np]) {
                *term = &text[start..end];
            }
            match ct.match_ids(
                &sh.index,
                &terms[..np],
                true,
                limit,
                |id| {
                    let rd = sh.index.reader();
                    let Some(r) = rd.get(id) else {
                        return false;
                    };
                    r.parent_id != 0 && self.pass_inner(sh, &rd, id, &r, true)
                },
                cancel,
            ) {
                Ok(ids) => {
                    self.scratch.content_in.extend(ids.iter().copied());
                    self.scratch.content_order = ids;
                }
                Err(content::ContentError::BadQuery) => {
                    self.skip_content(false);
                    self.has_content = false;
                }
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }

    fn skip_content(&mut self, negated: bool) {
        for i in 0..self.q.n_filters {
            let f = self.q.filters[i];
            if matches!(f.kind, query::FilterKind::Content(_)) && f.neg == negated {
                self.scratch.skip[i] = true;
                self.q.set_error(f.raw_off as usize);
            }
        }
    }

    /// `rd` is the caller's reader, created once per scan (not per record).
    fn pass(&mut self, sh: &Shared, rd: &Reader, id: u32, r: &Record) -> bool {
        self.pass_inner(sh, rd, id, r, false)
    }

    fn pass_inner(
        &mut self,
        sh: &Shared,
        rd: &Reader,
        id: u32,
        r: &Record,
        skip_pos_content: bool,
    ) -> bool {
        let idx = rd;
        if let Some(anchors) = &self.scratch.scope
            && !is_under(idx, id, anchors)
        {
            return false;
        }
        let offline = !self.scratch.offline.is_empty()
            && findit_sys::volumes::is_under_any(&sh.index, id, &self.scratch.offline);
        if offline && !self.scratch.allow_offline {
            return false;
        }
        let mut deferred = false;
        for i in 0..self.q.n_filters {
            let f = self.q.filters[i];
            if self.scratch.skip[i] || matches!(f.kind, query::FilterKind::Sort(_)) {
                continue;
            }
            if skip_pos_content && !f.neg && matches!(f.kind, query::FilterKind::Content(_)) {
                continue;
            }
            if matches!(
                f.kind,
                query::FilterKind::From(_) | query::FilterKind::Origin(_)
            ) {
                deferred = true;
                continue;
            }
            let ok = match f.kind {
                query::FilterKind::Ext(list) => ext_matches(idx.name(r), list, self.q),
                query::FilterKind::Size(range) => {
                    range.contains(r.size.min(i64::MAX as u64) as i64)
                }
                query::FilterKind::Dm(range) => range.contains(r.mtime_ns),
                query::FilterKind::Kind(kind) => match kind {
                    query::KindFilter::File => r.kind == findit_core::index::Kind::File,
                    query::KindFilter::Dir => r.kind == findit_core::index::Kind::Dir,
                    query::KindFilter::Package => r.kind == findit_core::index::Kind::Package,
                    query::KindFilter::Symlink => r.kind == findit_core::index::Kind::Symlink,
                },
                query::FilterKind::Types(bits) => {
                    ext_in_type_name(&mut self.scratch.fbuf, bits, idx.name(r))
                }
                query::FilterKind::Name(sub) => {
                    basename_has(&mut self.scratch.fbuf, idx.name(r), self.q.slice(sub))
                }
                query::FilterKind::Sort(_) => true,
                query::FilterKind::Is(flag) => match flag {
                    query::IsFlag::Hidden => r.flags & (1 << 0) != 0,
                    query::IsFlag::Cloud => r.flags & (1 << 1) != 0,
                    query::IsFlag::Local => r.flags & (1 << 1) == 0,
                    query::IsFlag::Offline => offline || r.flags & (1 << 4) != 0,
                    query::IsFlag::Recent => self.recent_set.contains(&id),
                },
                query::FilterKind::Path(sub) => self.parent_contains(sh, id, r, sub),
                query::FilterKind::In(_) | query::FilterKind::On(_) => {
                    is_under(idx, id, &self.scratch.in_anchors[i])
                }
                query::FilterKind::Content(_) => {
                    if f.neg {
                        self.scratch.content_out.contains(&id)
                    } else {
                        self.scratch.content_in.contains(&id)
                    }
                }
                query::FilterKind::Repo(_) => r.repo_id == self.scratch.repo_ids[i],
                query::FilterKind::Glob(g) => self.glob_matches(sh, id, g),
                query::FilterKind::Re(rt) => self.regex_matches(sh, i, id, rt),
                query::FilterKind::Tag(_) => self.scratch.tag_ids[i][..self.scratch.tag_id_n[i]]
                    .iter()
                    .any(|&tid| sh.tags.has_tag(id, tid)),
                query::FilterKind::Sem(_) => self.scratch.sem_in.contains(&id),
                query::FilterKind::From(_) | query::FilterKind::Origin(_) => true,
            };
            if ok == f.neg {
                return false;
            }
        }
        if deferred {
            for i in 0..self.q.n_filters {
                let f = self.q.filters[i];
                if !matches!(
                    f.kind,
                    query::FilterKind::From(_) | query::FilterKind::Origin(_)
                ) {
                    continue;
                }
                let Some(ok) = self.provenance_matches(sh, i, id, r) else {
                    return false;
                };
                if ok == f.neg {
                    return false;
                }
            }
        }
        true
    }

    /// `None` when the record was not tested (read budget spent); the filter
    /// is then flagged in `filter_error` and the record is not returned.
    fn provenance_matches(
        &mut self,
        sh: &Shared,
        slot: usize,
        id: u32,
        r: &Record,
    ) -> Option<bool> {
        use findit_sys::provenance::{Origin, Provenance};
        let cached = matches!(&self.scratch.provenance_cache, Some((cid, _)) if *cid == id);
        if !cached {
            let prov = if r.kind == findit_core::index::Kind::Dir {
                Provenance {
                    origin: Origin::Missing,
                    quarantine: None,
                }
            } else {
                if self.scratch.provenance_budget == 0 {
                    self.q.set_error(self.q.filters[slot].raw_off as usize);
                    return None;
                }
                self.scratch.provenance_budget -= 1;
                // rfrust L2: a path too long for the 1 KiB scratch (deep
                // trees, M2-108) is built on the heap, not skipped.
                match sh.index.write_path(id, &mut self.scratch.pbuf) {
                    Ok(path) => findit_sys::provenance::read(path),
                    Err(_) => match sh.index.path_alloc(id) {
                        Ok(path) => findit_sys::provenance::read(&path),
                        Err(_) => return Some(false),
                    },
                }
            };
            self.scratch.provenance_cache = Some((id, prov));
        }
        let prov = &self.scratch.provenance_cache.as_ref()?.1;
        Some(match self.q.filters[slot].kind {
            query::FilterKind::From(domain) => prov.from_matches(self.q.slice(domain)),
            query::FilterKind::Origin(query::OriginFilter::Unknown) => prov.hosts().is_empty(),
            query::FilterKind::Origin(query::OriginFilter::Known) => !prov.hosts().is_empty(),
            query::FilterKind::Origin(query::OriginFilter::Ambiguous) => prov.is_ambiguous(),
            query::FilterKind::Origin(query::OriginFilter::Quarantined) => {
                prov.quarantine.is_some()
            }
            _ => false,
        })
    }

    fn glob_matches(&mut self, sh: &Shared, id: u32, g: query::GlobTerm) -> bool {
        // Scratch instead of a zeroed 1 KiB array per record.
        let lower = &mut self.scratch.fbuf[..FILTER_PATH_BYTES];
        let hay = if g.anchored {
            let Ok(full) = sh.index.write_path(id, &mut self.scratch.pbuf) else {
                return false;
            };
            root_relative(&sh.roots, full)
        } else {
            sh.index.name_of(id)
        };
        if hay.len() >= lower.len() {
            return false;
        }
        for (out, &byte) in lower.iter_mut().zip(hay) {
            *out = byte.to_ascii_lowercase();
        }
        findit_core::ignore::match_glob(self.q.slice(g.pattern), &lower[..hay.len()])
    }

    fn regex_matches(&mut self, sh: &Shared, slot: usize, id: u32, rt: query::RegexTerm) -> bool {
        let Some(program) = self.scratch.regexes[slot].as_mut() else {
            return false;
        };
        let hay = if rt.on_path {
            let Ok(full) = sh.index.write_path(id, &mut self.scratch.pbuf) else {
                return false;
            };
            full
        } else {
            sh.index.name_of(id)
        };
        // Zig takes the address of an optional-unwrapped temporary Program;
        // only budget_exhausted mutates during matching, so reset that field
        // rather than copy the entire compiled program for every record.
        program.budget_exhausted = false;
        let hit = program.is_match(hay, &mut self.scratch.regex_budget);
        if program.budget_exhausted || self.scratch.regex_budget == 0 {
            if !self.scratch.regex_budget_warned {
                self.scratch.regex_budget_warned = true;
                crate::log_warn!(
                    "re: pattern length {} hit the step cap; remaining records are not tested",
                    self.q.slice(rt.pattern).len()
                );
            }
            self.q.set_error(self.q.filters[slot].raw_off as usize);
        }
        hit
    }

    fn parent_contains(&mut self, sh: &Shared, id: u32, r: &Record, sub: query::BufSlice) -> bool {
        let parent = if r.parent_id == 0 {
            score::path_dirname(sh.index.name_of(id)).unwrap_or(b"")
        } else {
            sh.index
                .write_path(r.parent_id, &mut self.scratch.pbuf)
                .unwrap_or(b"")
        };
        let folded = findit_core::text::fold::fold(&mut self.scratch.fbuf, parent);
        contains(folded, self.q.slice(sub))
    }
}

fn root_relative<'a>(roots: &[Vec<u8>], full: &'a [u8]) -> &'a [u8] {
    let mut best = 0;
    for root in roots {
        let root = strip_slash(root);
        if root.len() <= best || !full.starts_with(root) {
            continue;
        }
        if full.len() > root.len() && full[root.len()] != b'/' {
            continue;
        }
        best = root.len();
    }
    if best == 0 {
        return full.strip_prefix(b"/").unwrap_or(full);
    }
    if full.len() <= best + 1 {
        return b"";
    }
    &full[best + 1..]
}

fn ext_matches(name: &[u8], list: query::ExtList, q: &Query) -> bool {
    let Some(dot) = name.iter().rposition(|&b| b == b'.') else {
        return false;
    };
    if dot == 0 {
        return false;
    }
    let ext = &name[dot + 1..];
    if ext.is_ascii() || ext.len() > 1024 / 4 {
        return list.items[..list.n]
            .iter()
            .any(|&want| ext.eq_ignore_ascii_case(q.slice(want)));
    }
    let mut buf = [0; 1024];
    let folded = findit_core::text::fold::fold(&mut buf, ext);
    list.items[..list.n]
        .iter()
        .any(|&want| folded == q.slice(want))
}

fn folded_ext_slice<'a>(name: &[u8], buf: &'a mut [u8]) -> &'a [u8] {
    let Some(dot) = name.iter().rposition(|&b| b == b'.') else {
        return b"";
    };
    if dot == 0 {
        return b"";
    }
    let ext = &name[dot + 1..];
    if ext.is_empty() || ext.len() > buf.len() / 4 {
        return b"";
    }
    findit_core::text::fold::fold(buf, ext)
}

/// `buf` is caller scratch: a fresh zeroed 1 KiB array per candidate cost more
/// than the comparison itself (Zig leaves its stack buffer undefined).
fn ext_in_type_name(buf: &mut [u8], bits: u8, name: &[u8]) -> bool {
    query::ext_in_type(bits, folded_ext_slice(name, &mut buf[..1024]))
}

fn basename_has(buf: &mut [u8], name: &[u8], sub: &[u8]) -> bool {
    if sub.is_empty() {
        return false;
    }
    let buf = &mut buf[..1024];
    if name.len() > buf.len() / 4 {
        return contains(name, sub);
    }
    contains(findit_core::text::fold::fold(buf, name), sub)
}

fn is_under(idx: &Reader, id: u32, anchors: &[u32]) -> bool {
    let mut cur = id;
    for _ in 0..512 {
        if cur == 0 {
            break;
        }
        if anchors.contains(&cur) {
            return true;
        }
        let Some(record) = idx.get(cur) else {
            return false;
        };
        cur = record.parent_id;
    }
    false
}

pub fn resolve_anchor(sh: &Shared, raw: &[u8]) -> Vec<u32> {
    resolve_anchors(sh, raw).1
}

// The private boolean preserves the unknown-bookmark distinction for in:.
// Scope intentionally ignores it and keeps an empty set (matches nothing).
fn resolve_anchors(sh: &Shared, raw: &[u8]) -> (bool, Vec<u32>) {
    use std::os::unix::ffi::OsStrExt;
    let mut anchors = Vec::new();
    let mut path = raw;
    if let Some(name) = path.strip_prefix(b"@") {
        let Some(bookmark) = sh.extra.bookmark(name) else {
            return (false, anchors);
        };
        path = bookmark;
    }
    let mut home_buf = [0; FILTER_PATH_BYTES];
    if let Some(suffix) = path.strip_prefix(b"~") {
        let home = crate::env::get("HOME").unwrap_or_default();
        let home = strip_slash(&home);
        let len = home.len() + suffix.len();
        if len > home_buf.len() {
            return (true, anchors);
        }
        home_buf[..home.len()].copy_from_slice(home);
        home_buf[home.len()..len].copy_from_slice(suffix);
        path = &home_buf[..len];
    }
    path = strip_slash(path);
    if path.is_empty() {
        return (true, anchors);
    }
    let real = if path[0] == b'/' {
        std::fs::canonicalize(std::ffi::OsStr::from_bytes(path)).ok()
    } else {
        None
    };
    if let Some(real) = &real {
        let bytes = real.as_os_str().as_bytes();
        if bytes.len() <= FILTER_PATH_BYTES {
            path = strip_slash(bytes);
        }
    }
    if path[0] != b'/' {
        let mut buf = [0; FILTER_PATH_BYTES];
        for root in &sh.roots {
            let root = strip_slash(root);
            let len = root.len() + 1 + path.len();
            if len > buf.len() {
                continue;
            }
            buf[..root.len()].copy_from_slice(root);
            buf[root.len()] = b'/';
            buf[root.len() + 1..len].copy_from_slice(path);
            if let Some(id) = sh.index.lookup_path(&buf[..len]) {
                if anchors.len() == FILTER_MAX_ANCHORS {
                    break;
                }
                anchors.push(id);
            }
        }
        return (true, anchors);
    }
    if let Some(id) = sh.index.lookup_path(path) {
        anchors.push(id);
    }
    for root in &sh.roots {
        let root = strip_slash(root);
        let under = root.starts_with(path)
            && root.len() > path.len()
            && (path.len() == 1 || root[path.len()] == b'/');
        if !under {
            continue;
        }
        if let Some(id) = sh.index.lookup_path(root) {
            if anchors.len() == FILTER_MAX_ANCHORS {
                break;
            }
            anchors.push(id);
        }
    }
    (true, anchors)
}

#[cfg(test)]
mod search_filter_helper_tests {
    use super::*;

    // There are no Zig inline tests for lines 154–172 or 398–969. Its three
    // literal-extractor tests live with the independently ported candidates.
    #[test]
    fn slash_and_root_relative_quirks() {
        assert_eq!(strip_slash(b"///"), b"/");
        assert_eq!(strip_slash(b"/root///"), b"/root");
        assert_eq!(strip_slash(b""), b"");
        let roots = vec![b"/Users/me/Code/".to_vec(), b"/Users/me/Code/app".to_vec()];
        assert_eq!(
            root_relative(&roots, b"/Users/me/Code/app/src/main.rs"),
            b"src/main.rs"
        );
        assert_eq!(root_relative(&roots, b"/Users/me/Code/app"), b"");
        assert_eq!(
            root_relative(&roots, b"/Users/me/Code2/main.rs"),
            b"Users/me/Code2/main.rs"
        );
        // Root '/' fails the ordinary component-boundary check; fallback only
        // removes one slash, rather than treating it as a special root.
        assert_eq!(root_relative(&[b"/".to_vec()], b"/foo"), b"foo");
        assert_eq!(root_relative(&[b"/".to_vec()], b"//foo"), b"foo");
    }

    #[test]
    fn extension_and_basename_folding() {
        let mut q = Query::default();
        q.parse("ext:résumé,TXT".as_bytes(), 0, &mut || 0);
        let query::FilterKind::Ext(list) = q.filters[0].kind else {
            panic!("expected extension filter")
        };
        assert!(ext_matches("notes.RÉSUMÉ".as_bytes(), list, &q));
        assert!(ext_matches(b"notes.TXT", list, &q));
        assert!(!ext_matches(b".TXT", list, &q));
        assert!(!ext_matches(b"notes", list, &q));
        let mut scratch = [0; 4096];
        assert!(ext_in_type_name(
            &mut scratch,
            query::TYPE_DOC,
            b"notes.PDF"
        ));
        assert!(!ext_in_type_name(&mut scratch, query::TYPE_DOC, b".pdf"));
        assert!(basename_has(
            &mut scratch,
            "RÉSUMÉ.txt".as_bytes(),
            b"resume"
        ));
        assert!(!basename_has(&mut scratch, b"anything", b""));
        let mut oversized = vec![b'A'; 257];
        assert!(!basename_has(&mut scratch, &oversized, b"a"));
        oversized[0] = b'a';
        assert!(basename_has(&mut scratch, &oversized, b"a"));
        let mut buf = [0; 3];
        assert_eq!(folded_ext_slice(b"name.x", &mut buf), b"");
    }
}

// Candidate selection and filters-only/history search paths from search.zig.
fn candidates(idx: &Index, q: &Query) -> Vec<u32> {
    candidates_for(idx, q, q.positive_iter())
}

/// Union of per-branch candidate sets. Every branch is an AND of its atoms, so
/// each branch intersects its posting lists; the branches are then unioned.
fn candidates_or(idx: &Index, q: &Query) -> Vec<u32> {
    let mut out: Vec<u32> = Vec::new();
    for group in q.groups() {
        let list = candidates_for(idx, q, q.group_atoms(group));
        if !list.is_empty() {
            out = union_sorted(&out, &list);
        }
    }
    out
}

fn candidates_for<'a, I>(idx: &Index, q: &Query, atoms: I) -> Vec<u32>
where
    I: IntoIterator<Item = &'a query::Atom>,
{
    use findit_core::text::tokenize::{bigram_key, trigram_key};
    let mut lists = Vec::new();
    for atom in atoms {
        let a = q.atom_text(atom);
        if a.len() >= 3 {
            let mut mine = Vec::with_capacity(a.len() - 2);
            let mut sub_empty = false;
            for tri in a.windows(3) {
                let list = idx.tri_list(trigram_key(tri[0], tri[1], tri[2]));
                if list.is_empty() {
                    sub_empty = true;
                    break;
                }
                mine.push(list);
            }
            if atom.acronym_ok {
                let acr = acronym_list(idx, a);
                if acr.is_empty() {
                    if sub_empty {
                        return Vec::new();
                    }
                    lists.extend(mine);
                } else {
                    let sub = if sub_empty {
                        Vec::new()
                    } else {
                        intersect_all(mine)
                    };
                    lists.push(union_sorted(&sub, &acr));
                }
            } else {
                if sub_empty {
                    return Vec::new();
                }
                lists.extend(mine);
            }
        } else if a.len() == 2 {
            let mut list = bigram_union(idx, bigram_key(a[0], a[1]));
            if atom.acronym_ok {
                let acr = acronym_list(idx, a);
                if !acr.is_empty() {
                    list = union_sorted(&list, &acr);
                }
            }
            if list.is_empty() {
                return Vec::new();
            }
            lists.push(list);
        }
    }
    intersect_all(lists)
}

fn acronym_list(idx: &Index, a: &[u8]) -> Vec<u32> {
    let mut lists = Vec::with_capacity(a.len().saturating_sub(1));
    for pair in a.windows(2) {
        let list = idx.tri_list(findit_core::text::tokenize::acronym_key(pair[0], pair[1]));
        if list.is_empty() {
            return Vec::new();
        }
        lists.push(list);
    }
    intersect_all(lists)
}

fn intersect_all(mut lists: Vec<Vec<u32>>) -> Vec<u32> {
    lists.sort_unstable_by_key(Vec::len);
    let mut lists = lists.into_iter();
    let Some(mut current) = lists.next() else {
        return Vec::new();
    };
    for list in lists {
        if current.is_empty() {
            break;
        }
        // Compact in place: both postings are already sorted and unique.
        let mut j = 0;
        current.retain(|id| {
            while j < list.len() && list[j] < *id {
                j += 1;
            }
            if j < list.len() && list[j] == *id {
                j += 1;
                true
            } else {
                false
            }
        });
    }
    current
}

fn union_sorted(a: &[u32], b: &[u32]) -> Vec<u32> {
    let mut out = Vec::with_capacity(a.len() + b.len());
    let (mut i, mut j) = (0, 0);
    while i < a.len() || j < b.len() {
        if j >= b.len() || (i < a.len() && a[i] <= b[j]) {
            let v = a[i];
            if j < b.len() && b[j] == v {
                j += 1;
            }
            i += 1;
            out.push(v);
        } else {
            out.push(b[j]);
            j += 1;
        }
    }
    out
}

fn contains_all(hay: &score::Haystack, q: &Query) -> bool {
    q.positive_iter()
        .iter()
        .all(|a| contains(hay.base(), q.atom_text(a)))
}

fn bigram_union(idx: &Index, key: u16) -> Vec<u32> {
    use findit_core::text::tokenize::trigram_key;
    let n_ids = idx.count() as usize + 1;
    let mut bits = vec![0u64; n_ids.div_ceil(64)];
    let mut total = 0;
    let mut set_all = |list: &[u32]| {
        for &id in list {
            if (id as usize) < n_ids {
                bits[id as usize >> 6] |= 1u64 << (id & 63);
            }
        }
        total += list.len();
    };
    let mut list = Vec::new();
    let postings = idx.posting_reader();
    postings.bi_merged_into(key, &mut list);
    set_all(&list);
    let (x, y) = ((key >> 8) as u8, key as u8);
    for z in 0..=255u8 {
        postings.tri_merged_into(trigram_key(x, y, z), &mut list);
        set_all(&list);
        postings.tri_merged_into(trigram_key(z, x, y), &mut list);
        set_all(&list);
    }
    let mut out = Vec::with_capacity(total.min(n_ids));
    for (wi, mut word) in bits.into_iter().enumerate() {
        while word != 0 {
            out.push((wi * 64) as u32 + word.trailing_zeros());
            word &= word - 1;
        }
    }
    out
}

fn intersect(a: &[u32], b: &[u32], out: &mut Vec<u32>) {
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        if a[i] == b[j] {
            out.push(a[i]);
            i += 1;
            j += 1;
        } else if a[i] < b[j] {
            i += 1;
        } else {
            j += 1;
        }
    }
}

fn prerank(idx: &Index, cands: &mut Vec<u32>, q: &Query, max: usize) {
    let mut atom0 = q.atom_text(&q.atoms[0]);
    for atom in q.positive_iter() {
        let text = q.atom_text(atom);
        if text.len() >= 2 {
            atom0 = text;
            break;
        }
    }
    let mut keys = Vec::with_capacity(cands.len());
    for &id in cands.iter() {
        let Some(r) = idx.get(id) else { continue };
        let mut bbuf = [0u8; 512];
        let base = findit_core::text::fold::fold(&mut bbuf, idx.name_of(id));
        let tier: u64 = if base == atom0 || score::stem_of(base) == atom0 {
            0
        } else if base.starts_with(atom0) {
            1
        } else if contains(base, atom0) {
            2
        } else if r.parent_id != 0 {
            let mut pbuf = [0u8; 512];
            let parent = findit_core::text::fold::fold(&mut pbuf, idx.name_of(r.parent_id));
            if contains(parent, atom0) { 3 } else { 4 }
        } else {
            4
        };
        keys.push((tier << 56) | ((base.len().min(0xffff) as u64) << 32) | u64::from(id));
    }
    keys.sort_unstable();
    cands.clear();
    cands.extend(keys.into_iter().take(max).map(|key| key as u32));
}

fn prerank_or(idx: &Index, cands: &mut Vec<u32>, q: &Query, max: usize) {
    // One representative atom per OR branch: the longest atom of two or more
    // bytes. A one-byte branch still contributes a substring tier.
    let mut atoms: [&[u8]; query::MAX_GROUPS] = [b""; query::MAX_GROUPS];
    let mut n = 0;
    for group in q.groups() {
        if n == query::MAX_GROUPS {
            break;
        }
        let mut best = q
            .group_atoms(group)
            .first()
            .map(|a| q.atom_text(a))
            .unwrap_or(b"");
        for atom in q.group_atoms(group) {
            let text = q.atom_text(atom);
            if text.len() >= 2 {
                best = text;
                break;
            }
        }
        atoms[n] = best;
        n += 1;
    }
    let mut keys = Vec::with_capacity(cands.len());
    for &id in cands.iter() {
        let Some(r) = idx.get(id) else { continue };
        let mut bbuf = [0u8; 512];
        let base = findit_core::text::fold::fold(&mut bbuf, idx.name_of(id));
        let mut parent: Option<[u8; 512]> = None;
        let mut tier = 4u64;
        for &atom in &atoms[..n] {
            let t: u64 = if base == atom || score::stem_of(base) == atom {
                0
            } else if base.starts_with(atom) {
                1
            } else if contains(base, atom) {
                2
            } else if r.parent_id != 0 {
                let pbuf = parent.get_or_insert_with(|| {
                    let mut buf = [0u8; 512];
                    findit_core::text::fold::fold(&mut buf, idx.name_of(r.parent_id));
                    buf
                });
                if contains(pbuf, atom) { 3 } else { 4 }
            } else {
                4
            };
            tier = tier.min(t);
        }
        keys.push((tier << 56) | ((base.len().min(0xffff) as u64) << 32) | u64::from(id));
    }
    keys.sort_unstable();
    cands.clear();
    cands.extend(keys.into_iter().take(max).map(|key| key as u32));
}

fn glob_literal_run(pat: &[u8]) -> &[u8] {
    let mut best = &pat[..0];
    let mut i = 0;
    while i < pat.len() {
        match pat[i] {
            b'[' => {
                let Some(close) = pat[i + 1..].iter().position(|&ch| ch == b']') else {
                    return best;
                };
                i += close + 2;
                continue;
            }
            b'*' | b'?' | b']' | b'/' => {
                i += 1;
                continue;
            }
            b'\\' => {
                i += 2;
                continue;
            }
            _ => {}
        }
        let start = i;
        while i < pat.len() && !matches!(pat[i], b'*' | b'?' | b'[' | b']' | b'\\' | b'/') {
            i += 1;
        }
        if i - start > best.len() {
            best = &pat[start..i];
        }
    }
    best
}

fn regex_literal_run(pat: &[u8]) -> &[u8] {
    if pat.contains(&b'|') {
        return &pat[..0];
    }
    let mut best = &pat[..0];
    let (mut cur_start, mut cur_len, mut i) = (0, 0, 0);
    while i < pat.len() {
        let ch = pat[i];
        let literal = !matches!(
            ch,
            b'.' | b'*'
                | b'+'
                | b'?'
                | b'('
                | b')'
                | b'['
                | b']'
                | b'{'
                | b'}'
                | b'^'
                | b'$'
                | b'\\'
                | b'|'
        );
        if !literal {
            if ch == b'[' || ch == b'{' {
                let close = if ch == b'[' { b']' } else { b'}' };
                let mut end = i + 1;
                while end < pat.len() {
                    if pat[end] == b'\\' {
                        end += 2;
                        continue;
                    }
                    if pat[end] == close {
                        break;
                    }
                    end += 1;
                }
                i = end.min(pat.len());
            } else if ch == b'\\' {
                i += 1;
            }
            if cur_len > best.len() {
                best = &pat[cur_start..cur_start + cur_len];
            }
            cur_len = 0;
            i += 1;
            continue;
        }
        let next = pat.get(i + 1).copied().unwrap_or(0);
        if matches!(next, b'*' | b'?' | b'{') {
            if cur_len > best.len() {
                best = &pat[cur_start..cur_start + cur_len];
            }
            cur_len = 0;
            i += 1;
            continue;
        }
        if cur_len == 0 {
            cur_start = i;
        }
        cur_len += 1;
        i += 1;
    }
    if cur_len > best.len() {
        best = &pat[cur_start..cur_start + cur_len];
    }
    best
}

fn pattern_literal(q: &Query) -> &[u8] {
    let mut best: &[u8] = b"";
    for f in q.filter_list() {
        if f.neg {
            continue;
        }
        let lit = match f.kind {
            query::FilterKind::Glob(g) => glob_literal_run(q.slice(g.pattern)),
            query::FilterKind::Re(r) => regex_literal_run(q.slice(r.pattern)),
            _ => continue,
        };
        if lit.len() > best.len() {
            best = lit;
        }
    }
    best
}

fn prefilter(idx: &Index, lit: &[u8]) -> Option<Vec<u32>> {
    if lit.len() < 3 {
        return None;
    }
    let mut buf = [0u8; query::ATOM_CAP * 4];
    let lit = findit_core::text::fold::fold(&mut buf, lit);
    if lit.len() < 3 {
        return None;
    }
    let mut lists = Vec::with_capacity(lit.len() - 2);
    for tri in lit.windows(3) {
        let list = idx.tri_list(findit_core::text::tokenize::trigram_key(
            tri[0], tri[1], tri[2],
        ));
        if list.is_empty() {
            return Some(Vec::new());
        }
        lists.push(list);
    }
    Some(intersect_all(lists))
}

#[derive(Clone, Copy)]
struct ByMtime {
    id: u32,
    mtime_ns: i64,
}

fn sort_by_mtime(rows: &mut [ByMtime]) {
    rows.sort_unstable_by(|a, b| b.mtime_ns.cmp(&a.mtime_ns).then_with(|| a.id.cmp(&b.id)));
}

#[derive(Default, PartialEq, Eq)]
struct ExtKey {
    engine: usize,
    generation: u64,
    count: u32,
    dead: u32,
    live: u32,
    ops: u32,
    names_len: usize,
    fp: u64,
}

#[derive(Default)]
struct ExtCache {
    key: Option<ExtKey>,
    by_ext: HashMap<Vec<u8>, Vec<u32>>,
    mtime_ids: Vec<u32>,
    /// `mtime_ns` of each `mtime_ids` entry (same order: newest first).
    mtimes: Vec<i64>,
    /// The same ids by ascending size, built on the first `size:` query
    /// after a rebuild: (sizes, ids).
    by_size: Option<(Vec<u64>, Vec<u32>)>,
}

#[derive(PartialEq, Eq)]
enum ScanKind {
    Postings,
    MtimeAll,
    Bounded,
}

fn filters_scan_kind(q: &Query) -> ScanKind {
    let (mut pos, mut neg_ext, mut sized) = (false, false, false);
    for f in q.filter_list() {
        match f.kind {
            query::FilterKind::Ext(_) | query::FilterKind::Types(_) => {
                if f.neg {
                    neg_ext = true
                } else {
                    pos = true
                }
            }
            query::FilterKind::Size(_) | query::FilterKind::Dm(_) => sized = true,
            _ => {}
        }
    }
    if pos {
        ScanKind::Postings
    } else if sized || neg_ext {
        ScanKind::MtimeAll
    } else {
        ScanKind::Bounded
    }
}

fn index_fingerprint(idx: &Index) -> u64 {
    use std::hash::Hasher;
    // This is an in-process cache invalidation hash, not a persisted path hash.
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    hash.write_u64(0x45585431);
    for id in 1..=idx.count() {
        let Some(r) = idx.get(id) else { continue };
        hash.write(&id.to_ne_bytes());
        hash.write(&r.mtime_ns.to_ne_bytes());
        hash.write(&r.size.to_ne_bytes());
        hash.write(&r.parent_id.to_ne_bytes());
        hash.write_u8(r.kind as u8);
        hash.write(idx.name_of(id));
    }
    hash.finish()
}

fn ext_key_of(e: &Engine, sh: &Shared) -> ExtKey {
    let idx = &sh.index;
    ExtKey {
        engine: std::ptr::from_ref(e) as usize,
        generation: e.snapshot_gen.load(std::sync::atomic::Ordering::Acquire),
        count: idx.count(),
        dead: idx
            .dead_count
            .wrapping_add(idx.frozen.as_ref().map_or(0, |f| f.dead_count)),
        live: idx.live_count(),
        ops: sh.delta.ops_since_compact(),
        names_len: idx.names.len(),
        fp: if idx.count() <= 8192 {
            index_fingerprint(idx)
        } else {
            0
        },
    }
}

/// The newest-first ids, narrowed to the intersection of the query's
/// positive `dm:` ranges. Every id outside it fails those filters anyway, and
/// the cache key changes with every index op, so the cached mtimes are current.
/// The relative order is unchanged, so results are identical to a full scan.
fn mtime_window<'c>(cache: &'c ExtCache, q: &Query) -> &'c [u32] {
    let (mut lo, mut hi): (Option<i64>, Option<i64>) = (None, None);
    for f in q.filter_list() {
        if let query::FilterKind::Dm(range) = f.kind
            && !f.neg
        {
            lo = lo.max(range.min);
            hi = match (hi, range.max) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
        }
    }
    let start = hi.map_or(0, |hi| cache.mtimes.partition_point(|&m| m > hi));
    let end = lo.map_or(cache.mtimes.len(), |lo| {
        cache.mtimes.partition_point(|&m| m >= lo)
    });
    &cache.mtime_ids[start..end.max(start)]
}

fn has_positive_dm(q: &Query) -> bool {
    q.filter_list()
        .iter()
        .any(|f| !f.neg && matches!(f.kind, query::FilterKind::Dm(_)))
}

/// Ids inside the intersection of the query's positive `size:` ranges, or
/// None without one. Order differs from the full scan, but `filter_scan`
/// sorts everything that passes by (mtime, id), so results are identical.
fn size_window(idx: &Index, cache: &mut ExtCache, q: &Query) -> Option<Vec<u32>> {
    let (mut lo, mut hi): (Option<i64>, Option<i64>) = (None, None);
    let mut any = false;
    for f in q.filter_list() {
        if let query::FilterKind::Size(range) = f.kind
            && !f.neg
        {
            any = true;
            lo = lo.max(range.min);
            hi = match (hi, range.max) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
        }
    }
    if !any {
        return None;
    }
    let (sizes, ids) = cache.by_size.get_or_insert_with(|| {
        let rd = idx.reader();
        let mut rows: Vec<(u64, u32)> = cache
            .mtime_ids
            .iter()
            .filter_map(|&id| rd.get(id).map(|r| (r.size, id)))
            .collect();
        rows.sort_unstable();
        rows.into_iter().unzip()
    });
    // The filter compares sizes clamped to i64 (`pass_inner`); do the same.
    let clamp = |v: u64| v.min(i64::MAX as u64) as i64;
    let start = lo.map_or(0, |lo| sizes.partition_point(|&v| clamp(v) < lo));
    let end = hi.map_or(sizes.len(), |hi| sizes.partition_point(|&v| clamp(v) <= hi));
    Some(ids[start..end.max(start)].to_vec())
}

fn ext_cache_rebuild(idx: &Index, cache: &mut ExtCache, key: ExtKey) {
    let mut groups: HashMap<Vec<u8>, Vec<ByMtime>> = HashMap::new();
    let mut all = Vec::new();
    let mut ebuf = [0u8; 1024];
    for id in 1..=idx.count() {
        let Some(r) = idx.get(id) else { continue };
        if r.parent_id == 0 {
            continue;
        }
        let row = ByMtime {
            id,
            mtime_ns: r.mtime_ns,
        };
        all.push(row);
        let ext = folded_ext_slice(idx.name_of(id), &mut ebuf);
        if ext.is_empty() {
            continue;
        }
        if let Some(group) = groups.get_mut(ext) {
            group.push(row);
        } else {
            groups.insert(ext.to_vec(), vec![row]);
        }
    }
    sort_by_mtime(&mut all);
    cache.mtimes = all.iter().map(|r| r.mtime_ns).collect();
    cache.by_size = None;
    cache.mtime_ids = all.into_iter().map(|r| r.id).collect();
    cache.by_ext.clear();
    for (name, mut rows) in groups {
        sort_by_mtime(&mut rows);
        cache
            .by_ext
            .insert(name, rows.into_iter().map(|r| r.id).collect());
    }
    cache.key = Some(key);
}

fn union_ext_names(idx: &Index, cache: &ExtCache, names: &[&[u8]]) -> Vec<u32> {
    let mut rows = Vec::new();
    let rd = idx.reader();
    for name in names {
        let Some(ids) = cache.by_ext.get(*name) else {
            continue;
        };
        for &id in ids {
            if let Some(r) = rd.get(id) {
                rows.push(ByMtime {
                    id,
                    mtime_ns: r.mtime_ns,
                });
            }
        }
    }
    sort_by_mtime(&mut rows);
    rows.into_iter().map(|r| r.id).collect()
}

fn intersect_keep(order: &[u32], other: &[u32]) -> Vec<u32> {
    let set: IntSet<u32> = other.iter().copied().collect();
    let mut out = Vec::with_capacity(order.len().min(other.len()));
    out.extend(order.iter().copied().filter(|id| set.contains(id)));
    out
}

fn posting_candidates(e: &Engine, sh: &Shared, q: &Query, cache: &mut ExtCache) -> Vec<u32> {
    let key = ext_key_of(e, sh);
    if cache.key.as_ref() != Some(&key) {
        ext_cache_rebuild(&sh.index, cache, key);
    }
    if filters_scan_kind(q) == ScanKind::MtimeAll {
        if !has_positive_dm(q)
            && let Some(ids) = size_window(&sh.index, cache, q)
        {
            return ids;
        }
        return mtime_window(cache, q).to_vec();
    }
    let mut current: Option<Vec<u32>> = None;
    for f in q.filter_list() {
        if f.neg {
            continue;
        }
        let piece = match f.kind {
            query::FilterKind::Ext(list) => {
                let mut names: [&[u8]; query::MAX_EXT] = [b""; query::MAX_EXT];
                for (i, item) in list.items[..list.n].iter().enumerate() {
                    names[i] = q.slice(*item);
                }
                union_ext_names(&sh.index, cache, &names[..list.n])
            }
            query::FilterKind::Types(bits) => {
                let mut names: [&[u8]; 96] = [b""; 96];
                let mut n = 0;
                for group in query::TYPE_GROUPS {
                    if bits & group.bit == 0 {
                        continue;
                    }
                    for &ext in group.exts {
                        if n == names.len() {
                            break;
                        }
                        names[n] = ext;
                        n += 1;
                    }
                }
                union_ext_names(&sh.index, cache, &names[..n])
            }
            _ => continue,
        };
        current = Some(match current {
            None => piece,
            Some(order) => intersect_keep(&order, &piece),
        });
    }
    current.unwrap_or_default()
}

fn lookup_live(idx: &Index, path: &[u8]) -> Option<u32> {
    use std::os::unix::ffi::OsStrExt;
    if let Some(id) = idx.lookup_path(path) {
        return Some(id);
    }
    if path.first() == Some(&b'/')
        && let Ok(real) = std::fs::canonicalize(std::ffi::OsStr::from_bytes(path))
    {
        let p = findit_core::ignore::strip_slash(real.as_os_str().as_bytes());
        if p != path
            && let Some(id) = idx.lookup_path(p)
        {
            return Some(id);
        }
    }
    lookup_unique_basename(idx, path)
}

fn paths_agree(got: &[u8], want: &[u8]) -> bool {
    let g = findit_core::ignore::strip_slash(got);
    let w = findit_core::ignore::strip_slash(want);
    !g.is_empty() && !w.is_empty() && (g == w || g.ends_with(w) || w.ends_with(g))
}

fn lookup_unique_basename(idx: &Index, full: &[u8]) -> Option<u32> {
    let base_raw = score::path_basename(full);
    if !(3..=80).contains(&base_raw.len()) {
        return None;
    }
    let mut buf = [0u8; 320];
    let folded = findit_core::text::fold::fold(&mut buf[..base_raw.len() * 4], base_raw);
    if folded.len() < 3 {
        return None;
    }
    let mut acc: Option<Vec<u32>> = None;
    let mut tmp = Vec::new();
    for tri in folded.windows(3) {
        let list = idx.tri_list(findit_core::text::tokenize::trigram_key(
            tri[0], tri[1], tri[2],
        ));
        if list.is_empty() {
            return None;
        }
        if let Some(current) = acc.as_mut() {
            tmp.clear();
            intersect(current, &list, &mut tmp);
            std::mem::swap(current, &mut tmp);
            if current.is_empty() {
                return None;
            }
        } else {
            acc = Some(list);
        }
    }
    let mut found = None;
    let mut pathbuf = [0u8; 1024];
    for id in acc? {
        let Some(r) = idx.get(id) else { continue };
        if r.parent_id == 0 {
            continue;
        }
        let Some(hay) = build_hay(idx, id) else {
            continue;
        };
        let Ok(path) = idx.write_path(id, &mut pathbuf) else {
            continue;
        };
        let same = score::path_basename(path) == base_raw || hay.base() == folded;
        if !same || !paths_agree(path, full) {
            continue;
        }
        if found.is_some() {
            return None;
        }
        found = Some(id);
    }
    found
}

fn exact_old_name(old_base: &[u8], q: &Query) -> bool {
    if q.is_or() {
        return q.groups().iter().any(|g| {
            let needle = q.group_needle(g);
            needle.len() >= 2 && (old_base == needle || score::stem_of(old_base) == needle)
        });
    }
    q.needle().len() >= 2 && (old_base == q.needle() || score::stem_of(old_base) == q.needle())
}

fn tier_from_old(old_base: &[u8], q: &Query) -> u8 {
    if q.is_or() {
        let mut best = score::TIER_PATH;
        for group in q.groups() {
            if q.group_negated(group)
                .iter()
                .any(|a| contains(old_base, q.atom_text(a)))
            {
                continue;
            }
            let needle = q.group_needle(group);
            let exact = old_base == needle || score::stem_of(old_base) == needle;
            let prefix = exact || (group.atom_len == 1 && old_base.starts_with(needle));
            best = best.min(score::match_tier(exact, prefix, true, false));
        }
        return best;
    }
    let needle = if q.n == 1 {
        q.atom_text(&q.atoms[0])
    } else {
        q.needle()
    };
    let exact = old_base == needle || score::stem_of(old_base) == needle;
    let prefix = exact || (q.n == 1 && old_base.starts_with(needle));
    score::match_tier(exact, prefix, true, false)
}

fn atom_mask(old_base: &[u8], q: &Query) -> u32 {
    let mut mask = 0;
    for (i, a) in q.positive_iter().iter().take(32).enumerate() {
        if contains(old_base, q.atom_text(a)) {
            mask |= 1u32 << i;
        }
    }
    mask
}

fn neg_on_text(text: &[u8], q: &Query) -> bool {
    q.negated_iter()
        .iter()
        .any(|a| contains(text, q.atom_text(a)))
}

/// L-02 (proposed — owner to confirm): search hits come from current names
/// only. A previous name recorded in rename history never adds a hit; it
/// only annotates (`HIT_RENAMED`) a file that already matched by its current
/// name. Moves stay resolvable through `history_lookup`. Set to `true` to
/// restore the legacy "find a file by a former basename" rows, which make a
/// swap (`alpha`↔`beta` through `temporary`) return the swapped file for both
/// names and the vanished temporary name (P2-30's "one hit per final name").
pub const OLD_NAME_HITS: bool = false;

fn merge_old_names(e: &Engine, sh: &Shared, ctx: &mut FilterCtx, rows: &mut Vec<Scored>) {
    if ctx.q.n == 0 {
        return;
    }
    let mut texts: [&[u8]; query::MAX_ATOMS] = [b""; query::MAX_ATOMS];
    for (i, atom) in ctx.q.positive_iter().iter().enumerate() {
        texts[i] = ctx.q.atom_text(atom);
    }
    let mut matches = if ctx.q.is_or() {
        // One lineaged old name can match several branches; the caller dedupes
        // on the resolved path, so collect each branch and continue.
        let mut all = Vec::new();
        let mut group_texts: [&[u8]; query::MAX_ATOMS] = [b""; query::MAX_ATOMS];
        for group in ctx.q.groups() {
            let atoms = ctx.q.group_atoms(group);
            for (i, atom) in atoms.iter().enumerate().take(query::MAX_ATOMS) {
                group_texts[i] = ctx.q.atom_text(atom);
            }
            all.extend(e.history.match_old_basenames(&group_texts[..atoms.len()]));
        }
        all
    } else {
        e.history.match_old_basenames(&texts[..ctx.q.n])
    };
    if ctx.q.is_or() {
        let mut seen = std::collections::HashSet::new();
        matches.retain(|m| seen.insert(m.path.clone()));
    }
    let idx = &sh.index;
    let mut pathbuf = [0u8; 1024];
    for m in matches {
        if m.deleted || !exact_old_name(&m.old_base, ctx.q) {
            continue;
        }
        let Some(id) = lookup_live(idx, &m.path) else {
            continue;
        };
        if let Some(row) = rows.iter_mut().find(|r| r.id == id) {
            row.flags |= HIT_RENAMED;
            continue;
        }
        if !OLD_NAME_HITS {
            continue;
        }
        let Some(r) = idx.get(id) else { continue };
        if ctx.active && !ctx.pass(sh, &idx.reader(), id, &r) {
            continue;
        }
        let Some(hay) = build_hay(idx, id) else {
            continue;
        };
        if neg_drops(&hay, ctx.q) || neg_on_text(&m.old_base, ctx.q) {
            continue;
        }
        let path = full_path(idx, id, &mut pathbuf);
        let path: &[u8] = &path;
        let tier = tier_from_old(&m.old_base, ctx.q);
        let final_score = match tier {
            score::TIER_EXACT => 1.35,
            score::TIER_PREFIX => 1.10,
            _ => 0.85,
        };
        rows.push(Scored {
            id,
            final_score,
            path_len: path.len() as u32,
            base_len: base_raw(idx, id).len() as u32,
            flags: HIT_RENAMED | HIT_BASENAME_MATCH,
            tier,
            mask: atom_mask(&m.old_base, ctx.q),
            ..Scored::default()
        });
    }
}

fn filter_scan(
    e: &Engine,
    sh: &Shared,
    ctx: &mut FilterCtx,
    recent_set: &IntSet<u32>,
    ext_cache: &mut ExtCache,
    pre: Option<&[u32]>,
    cancel: Cancellation<'_>,
) -> SearchResult {
    let idx = &sh.index;
    let indexed = if pre.is_none() {
        match filters_scan_kind(ctx.q) {
            ScanKind::Postings | ScanKind::MtimeAll => {
                Some(posting_candidates(e, sh, ctx.q, ext_cache))
            }
            ScanKind::Bounded => None,
        }
    } else {
        None
    };
    let recents = if indexed.is_some() {
        Vec::new()
    } else {
        recent_ids(sh)
    };
    let limit = idx.count();
    let mut pass = Vec::new();
    let rd = idx.reader();
    let mut neg_hay = Box::<score::Haystack>::default();
    let mut neg_path = [0; 1024];
    let mut visits = 0u64;
    let mut visit = |id: u32| {
        if visits.is_multiple_of(4096) && cancel.is_canceled() {
            return false;
        }
        visits += 1;
        #[cfg(test)]
        if visits.is_multiple_of(4096) {
            e.filter_scan_visits
                .store(visits, std::sync::atomic::Ordering::Release);
        }
        let Some(r) = rd.get(id) else {
            return true;
        };
        if r.parent_id == 0 || (ctx.active && !ctx.pass(sh, &rd, id, &r)) {
            return true;
        }
        if ctx.q.n_neg > 0 {
            let Some(hay) = build_hay_in(idx, id, &mut neg_hay, &mut neg_path) else {
                return true;
            };
            if neg_drops(hay, ctx.q) {
                return true;
            }
        }
        pass.push(ByMtime {
            id,
            mtime_ns: r.mtime_ns,
        });
        true
    };
    for id in recents {
        if !visit(id) {
            return SearchResult::default();
        }
    }
    if let Some(ids) = &indexed {
        for &id in ids {
            if !visit(id) {
                return SearchResult::default();
            }
        }
    } else if let Some(ids) = pre {
        for &id in ids {
            if !recent_set.contains(&id) && !visit(id) {
                return SearchResult::default();
            }
        }
    } else {
        for id in 1..=limit {
            if !recent_set.contains(&id) && !visit(id) {
                return SearchResult::default();
            }
        }
    }
    if cancel.is_canceled() {
        return SearchResult::default();
    }
    // A filter-only query is a normal File-types/Sort workflow. mtime is only
    // the default order; an explicit `sort:` must order every match before the
    // limit picks its window.
    let order = SortOrder::from_query(ctx.q);
    if order.is_none() {
        sort_by_mtime(&mut pass);
    }
    let mut ids: Vec<u32> = pass.iter().map(|p| p.id).collect();
    if let Some(order) = order {
        sort_ids(sh, &mut ids, order);
    }
    let k = ids.len().min(max_results(e, sh));
    let mut rows = Vec::with_capacity(k);
    let mut pathbuf = [0; 1024];
    for (i, &id) in ids[..k].iter().enumerate() {
        if build_hay(idx, id).is_none() {
            continue;
        }
        let path = full_path(idx, id, &mut pathbuf);
        let path: &[u8] = &path;
        rows.push(Scored {
            id,
            path_len: path.len() as u32,
            base_len: base_raw(idx, id).len() as u32,
            score: (1000 - i.min(999)) as u16,
            flags: if recent_set.contains(&id) {
                HIT_RECENT
            } else {
                0
            },
            ..Scored::default()
        });
    }
    let mut result = build_hits(sh, &rows, &[]);
    result.candidates = pass.len();
    result.scored = rows.len();
    result
}

fn content_scan(
    e: &Engine,
    sh: &Shared,
    ctx: &mut FilterCtx,
    recent_set: &IntSet<u32>,
    cancel: Cancellation<'_>,
) -> SearchResult {
    // With an explicit order the scan cannot stop at the limit: the
    // requested window is chosen after ordering every match.
    let order = SortOrder::from_query(ctx.q);
    let mut rows = Vec::with_capacity(ctx.scratch.content_order.len().min(max_results(e, sh)));
    let mut pathbuf = [0u8; 1024];
    for i in 0..ctx.scratch.content_order.len() {
        if i.is_multiple_of(256) && cancel.is_canceled() {
            return SearchResult::default();
        }
        if order.is_none() && rows.len() >= max_results(e, sh) {
            break;
        }
        let id = ctx.scratch.content_order[i];
        let rd = sh.index.reader();
        let Some(r) = rd.get(id) else { continue };
        if r.parent_id == 0 || !ctx.pass(sh, &rd, id, &r) {
            continue;
        }
        let Some(hay) = build_hay(&sh.index, id) else {
            continue;
        };
        if ctx.q.n_neg > 0 && neg_drops(&hay, ctx.q) {
            continue;
        }
        let path = full_path(&sh.index, id, &mut pathbuf);
        let path: &[u8] = &path;
        rows.push(Scored {
            id,
            path_len: path.len() as u32,
            base_len: base_raw(&sh.index, id).len() as u32,
            score: (1000 - (rows.len() * 4).min(999)) as u16,
            flags: HIT_CONTENT
                | if recent_set.contains(&id) {
                    HIT_RECENT
                } else {
                    0
                },
            ..Scored::default()
        });
    }
    if let Some(order) = order {
        sort_rows(sh, &mut rows, order);
        rows.truncate(max_results(e, sh));
    }
    let mut result = build_hits(sh, &rows, &[]);
    result.candidates = ctx.scratch.content_order.len();
    result.scored = rows.len();
    result
}

fn semantic_scan(
    e: &Engine,
    sh: &Shared,
    ctx: &mut FilterCtx,
    recent_set: &IntSet<u32>,
    cancel: Cancellation<'_>,
) -> SearchResult {
    // With an explicit order the scan cannot stop at the limit: the
    // requested window is chosen after ordering every match.
    let order = SortOrder::from_query(ctx.q);
    let mut rows = Vec::with_capacity(ctx.scratch.sem_order.len().min(max_results(e, sh)));
    let mut pathbuf = [0u8; 1024];
    for i in 0..ctx.scratch.sem_order.len() {
        if i.is_multiple_of(256) && cancel.is_canceled() {
            return SearchResult::default();
        }
        if order.is_none() && rows.len() >= max_results(e, sh) {
            break;
        }
        let id = ctx.scratch.sem_order[i];
        let rd = sh.index.reader();
        let Some(r) = rd.get(id) else { continue };
        if r.parent_id == 0 || !ctx.pass(sh, &rd, id, &r) {
            continue;
        }
        let Some(hay) = build_hay(&sh.index, id) else {
            continue;
        };
        if ctx.q.n_neg > 0 && neg_drops(&hay, ctx.q) {
            continue;
        }
        let path = full_path(&sh.index, id, &mut pathbuf);
        let path: &[u8] = &path;
        rows.push(Scored {
            id,
            path_len: path.len() as u32,
            base_len: base_raw(&sh.index, id).len() as u32,
            score: (1000 - (rows.len() * 4).min(999)) as u16,
            flags: if recent_set.contains(&id) {
                HIT_RECENT
            } else {
                0
            },
            ..Scored::default()
        });
    }
    if let Some(order) = order {
        sort_rows(sh, &mut rows, order);
        rows.truncate(max_results(e, sh));
    }
    let mut result = build_hits(sh, &rows, &[]);
    result.candidates = ctx.scratch.sem_order.len();
    result.scored = rows.len();
    result
}

#[cfg(test)]
mod candidate_tests {
    use super::*;

    #[test]
    fn glob_literal_run_terminates_and_finds_the_longest_mandatory_run() {
        let cases: &[(&[u8], &[u8])] = &[
            (b"*.swift", b".swift"),
            (b"src/**/test_*.rs", b"test_"),
            (b"**/*.min.js", b".min.js"),
            (b"abc", b"abc"),
            (b"ab/cde", b"cde"),
            (b"[a]b", b"b"),
            (b"[abc]", b""),
            (b"[0-9]*.txt", b".txt"),
            (b"*", b""),
            (b"**", b""),
            (b"/", b""),
            (b"///", b""),
            (b"*/*/*", b""),
            (b"**/**", b""),
            (b"[[[[[", b""),
        ];
        for &(pat, expected) in cases {
            assert_eq!(glob_literal_run(pat), expected, "{pat:?}");
        }
        for pat in [b"\\\\".as_slice(), b"a\\", b""] {
            let _ = glob_literal_run(pat);
        }
    }

    #[test]
    fn regex_literal_run_is_conservative_and_terminates() {
        let cases: &[(&[u8], &[u8])] = &[
            (b"invoice-\\d+", b"invoice-"),
            (b"^main\\.swift$", b"swift"),
            (b"abc*", b"ab"),
            (b"a*", b""),
            (b"foo|bar", b""),
            (b"(a+)+", b"a"),
            (b"(a*)+", b""),
            (b"a?", b""),
            (b".*", b""),
        ];
        for &(pat, expected) in cases {
            assert_eq!(regex_literal_run(pat), expected, "{pat:?}");
        }
        for pat in [b"\\\\".as_slice(), b"{}{}{}", b""] {
            let _ = regex_literal_run(pat);
        }
    }

    #[test]
    fn pattern_literal_ignores_negated_terms() {
        let mut q = Query::default();
        q.parse(b"!glob:*.min.js", 0, &mut || 0);
        assert_eq!(pattern_literal(&q), b"");
        let mut q = Query::default();
        q.parse(b"glob:*.swift", 0, &mut || 0);
        assert_eq!(pattern_literal(&q), b".swift");
        let mut q = Query::default();
        q.parse(b"glob:*.rs re:invoice-\\d+", 0, &mut || 0);
        assert_eq!(pattern_literal(&q), b"invoice-");
    }

    #[test]
    fn posting_intersections_and_unions_preserve_their_order() {
        let mut out = vec![0];
        intersect(&[1, 3, 5, 7], &[2, 3, 7], &mut out);
        assert_eq!(out, [0, 3, 7]);
        assert_eq!(
            intersect_all(vec![vec![1, 3, 5, 7], vec![3, 7], vec![2, 7]]),
            [7]
        );
        assert!(intersect_all(Vec::new()).is_empty());
        assert!(intersect_all(vec![vec![1], Vec::new()]).is_empty());
        assert_eq!(union_sorted(&[1, 3, 7], &[2, 3, 5]), [1, 2, 3, 5, 7]);
        assert_eq!(intersect_keep(&[7, 3, 5, 1], &[1, 7, 5]), [7, 5, 1]);
    }

    #[test]
    fn prefilter_distinguishes_short_literals_from_missing_postings() {
        let idx = Index::new();
        assert_eq!(prefilter(&idx, b"ab"), None);
        assert_eq!(prefilter(&idx, b"absent"), Some(Vec::new()));
    }

    fn filtered(filters: &[(bool, query::FilterKind)]) -> Query {
        let mut q = Query::default();
        for (i, &(neg, kind)) in filters.iter().enumerate() {
            q.filters[i] = query::Filter {
                neg,
                raw_off: 0,
                kind,
            };
        }
        q.n_filters = filters.len();
        q
    }

    fn range(min: Option<i64>, max: Option<i64>) -> query::Range {
        query::Range { min, max }
    }

    /// The narrowed scans must contain exactly the ids the filters accept:
    /// inclusive bounds, intersected positive ranges, negated ranges ignored.
    #[test]
    fn mtime_and_size_windows_hold_exactly_the_matching_ids() {
        let mut cache = ExtCache {
            mtime_ids: vec![6, 5, 4, 3, 2, 1],
            mtimes: vec![60, 50, 40, 40, 20, 10],
            ..ExtCache::default()
        };
        let dm = |filters: &[(bool, query::FilterKind)]| {
            mtime_window(&cache, &filtered(filters)).to_vec()
        };
        use query::FilterKind::{Dm, Size};
        assert_eq!(dm(&[(false, Dm(range(Some(20), Some(40))))]), [4, 3, 2]);
        assert_eq!(dm(&[(false, Dm(range(Some(41), None)))]), [6, 5]);
        assert_eq!(dm(&[(false, Dm(range(None, Some(10))))]), [1]);
        assert_eq!(
            dm(&[
                (false, Dm(range(Some(10), Some(50)))),
                (false, Dm(range(Some(40), None)))
            ]),
            [5, 4, 3]
        );
        assert_eq!(
            dm(&[(true, Dm(range(Some(20), Some(40))))]),
            [6, 5, 4, 3, 2, 1]
        );
        assert_eq!(dm(&[(false, Dm(range(Some(70), None)))]), [] as [u32; 0]);
        assert_eq!(
            dm(&[(false, Dm(range(Some(50), Some(20))))]),
            [] as [u32; 0]
        );

        cache.by_size = Some((vec![0, 100, 100, 200, u64::MAX], vec![3, 1, 6, 2, 5]));
        let idx = Index::new();
        let mut size = |filters: &[(bool, query::FilterKind)]| {
            size_window(&idx, &mut cache, &filtered(filters))
        };
        assert_eq!(
            size(&[(false, Size(range(Some(100), Some(200))))]),
            Some(vec![1, 6, 2])
        );
        assert_eq!(size(&[(false, Size(range(None, Some(99))))]), Some(vec![3]));
        assert_eq!(
            size(&[(false, Size(range(Some(i64::MAX), None)))]),
            Some(vec![5]),
            "sizes clamp to i64"
        );
        assert_eq!(size(&[(true, Size(range(Some(100), None)))]), None);
        assert_eq!(size(&[(false, Dm(range(Some(1), None)))]), None);
    }
}

#[cfg(test)]
mod name_order_tests {
    use super::cmp_names;
    use std::cmp::Ordering;

    /// The re-review's cycle: zero-padded runs tie numerically, and the old
    /// raw-length fallback made `a0001 < a00001a < a1z < a0001` all true.
    const CYCLE: [&str; 3] = ["a0001", "a00001a", "a1z"];

    fn permutations<'a>(values: &[&'a str]) -> Vec<Vec<&'a str>> {
        if values.len() <= 1 {
            return vec![values.to_vec()];
        }
        let mut out = Vec::new();
        for (index, &head) in values.iter().enumerate() {
            let mut rest = values.to_vec();
            rest.remove(index);
            for mut tail in permutations(&rest) {
                let mut row = vec![head];
                row.append(&mut tail);
                out.push(row);
            }
        }
        out
    }

    #[test]
    fn zero_padded_runs_do_not_form_a_cycle() {
        for (index, name) in CYCLE.iter().enumerate() {
            for other in &CYCLE[index + 1..] {
                let forward = cmp_names(name.as_bytes(), other.as_bytes());
                let backward = cmp_names(other.as_bytes(), name.as_bytes());
                assert_eq!(forward, backward.reverse(), "{name} vs {other}");
                assert_ne!(forward, Ordering::Equal, "{name} vs {other} must differ");
            }
        }
    }

    /// A `sort_by` over every input permutation must produce one order.
    #[test]
    fn every_permutation_sorts_to_the_same_order() {
        let mut expected: Option<Vec<&str>> = None;
        for mut row in permutations(&CYCLE) {
            row.sort_by(|a, b| cmp_names(a.as_bytes(), b.as_bytes()));
            match &expected {
                None => expected = Some(row),
                Some(first) => assert_eq!(&row, first, "permutation produced a different order"),
            }
        }
    }

    #[test]
    fn order_is_transitive_and_antisymmetric_over_a_corpus() {
        let names = [
            "a0001", "a00001a", "a1", "a1z", "a01", "a001", "file2", "file10", "file010", "file 2",
            "file-2", "file.2", "file_2", "File3", "a", "a0", "a00", "a1a", "b1", "1", "01", "001",
            "",
        ];
        for left in names.iter() {
            for right in names.iter() {
                let forward = cmp_names(left.as_bytes(), right.as_bytes());
                let backward = cmp_names(right.as_bytes(), left.as_bytes());
                assert_eq!(forward, backward.reverse(), "{left:?} vs {right:?}");
            }
        }
        // Transitivity over every triple. A non-total order only fails here.
        for first in names.iter() {
            for second in names.iter() {
                for third in names.iter() {
                    let (ab, bc, ac) = (
                        cmp_names(first.as_bytes(), second.as_bytes()),
                        cmp_names(second.as_bytes(), third.as_bytes()),
                        cmp_names(first.as_bytes(), third.as_bytes()),
                    );
                    if ab != Ordering::Greater && bc != Ordering::Greater {
                        assert_ne!(
                            ac,
                            Ordering::Greater,
                            "{first:?} <= {second:?} <= {third:?}"
                        );
                    }
                    if ab == Ordering::Less && bc == Ordering::Less {
                        assert_eq!(ac, Ordering::Less, "{first:?} < {second:?} < {third:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn numeric_runs_and_case_still_order_naturally() {
        // Equal numeric runs fall back to raw spelling, so the padded spellings
        // of 7 sort together, shortest spelling last ('0' < '7').
        let ordered = [
            "file 2.txt",
            "file-2.txt",
            "file.2.txt",
            "file1.txt",
            "file2.txt",
            "File3.txt",
            "file0007.txt",
            "file007.txt",
            "file7.txt",
            "file10.txt",
            "file_2.txt",
            "fileé.txt",
            "fíle0.txt",
        ];
        for pair in ordered.windows(2) {
            assert_eq!(
                cmp_names(pair[0].as_bytes(), pair[1].as_bytes()),
                Ordering::Less,
                "{} should precede {}",
                pair[0],
                pair[1]
            );
        }
    }
}
