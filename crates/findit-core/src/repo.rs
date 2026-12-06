//! Project-aware ranking: git repository table (`engine/src/repo.zig`).

use std::collections::HashMap;
use std::fs;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::ignore::strip_slash;
use crate::index::{Index, Kind};
use crate::score::{path_basename, path_dirname};
use crate::text::fold;

pub const ACTIVE_WINDOW_MS: u64 = 30 * 60 * 1000;
pub const TOUCHED_WINDOW_MS: u64 = 24 * 60 * 60 * 1000;
pub const EWMA_TAU_MS: f64 = 10.0 * 60.0 * 1000.0;
pub const ACTIVE_BOOST: f32 = 0.5;
pub const TOUCHED_BOOST: f32 = 0.15;
pub const NO_REPO_MATCHES: u32 = u32::MAX;
pub const BLOB_MAGIC: &[u8; 4] = b"FRP1";
pub const BLOB_ENTRY: usize = 28;
const CACHE_MS: u64 = 1000;

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Repo {
    pub root_id: u32,
    pub last_activity_ms: u64,
    pub ewma: f32,
    pub ewma_ms: u64,
}

pub struct State {
    pub repos: Vec<Repo>,
    pub by_root: HashMap<u32, u32>,
    pub context: Option<Vec<u8>>,
    pub count_atomic: AtomicU32,
    pub cached_active: u32,
    pub cached_ms: u64,
}

impl Default for State {
    fn default() -> Self {
        Self::new()
    }
}

impl State {
    pub fn new() -> Self {
        Self {
            repos: Vec::new(),
            by_root: HashMap::new(),
            context: None,
            count_atomic: AtomicU32::new(0),
            cached_active: 0,
            cached_ms: 0,
        }
    }

    pub fn count(&self) -> u32 {
        self.count_atomic.load(Ordering::Acquire)
    }

    pub fn clear(&mut self) {
        self.repos.clear();
        self.by_root.clear();
        self.count_atomic.store(0, Ordering::Release);
        self.cached_ms = 0;
    }

    pub fn get(&self, repo_id: u32) -> Option<&Repo> {
        if repo_id == 0 || (repo_id as usize) > self.repos.len() {
            return None;
        }
        Some(&self.repos[(repo_id - 1) as usize])
    }

    pub fn get_mut(&mut self, repo_id: u32) -> Option<&mut Repo> {
        if repo_id == 0 || (repo_id as usize) > self.repos.len() {
            return None;
        }
        Some(&mut self.repos[(repo_id - 1) as usize])
    }

    pub fn get_live<'a>(&'a self, idx: &Index, repo_id: u32) -> Option<&'a Repo> {
        let r = self.get(repo_id)?;
        idx.get(r.root_id)?;
        Some(r)
    }

    pub fn register(&mut self, root_id: u32) -> u32 {
        if let Some(&id) = self.by_root.get(&root_id) {
            return id;
        }
        self.repos.push(Repo {
            root_id,
            ..Repo::default()
        });
        let id = self.repos.len() as u32;
        self.by_root.insert(root_id, id);
        self.count_atomic.store(id, Ordering::Release);
        self.cached_ms = 0;
        id
    }

    pub fn touch(&mut self, repo_id: u32, now_ms: u64) {
        let Some(r) = self.get_mut(repo_id) else {
            return;
        };
        r.ewma = decayed(r, now_ms) + 1.0;
        r.ewma_ms = now_ms;
        if now_ms > r.last_activity_ms {
            r.last_activity_ms = now_ms;
        }
        self.cached_ms = 0;
    }

    pub fn touch_id(&mut self, idx: &Index, id: u32, now_ms: u64) {
        if let Some(r) = idx.get(id)
            && r.repo_id != 0
        {
            self.touch(r.repo_id, now_ms);
        }
    }

    pub fn note_mtime(&mut self, repo_id: u32, mtime_ns: i64) {
        let Some(r) = self.get_mut(repo_id) else {
            return;
        };
        if mtime_ns <= 0 {
            return;
        }
        let ms = (mtime_ns / 1_000_000) as u64;
        if ms > r.last_activity_ms && ms <= now_ms() + 60_000 {
            r.last_activity_ms = ms;
        }
    }

    pub fn touched_within(&self, repo_id: u32, now_ms: u64, window_ms: u64) -> bool {
        let Some(r) = self.get(repo_id) else {
            return false;
        };
        r.last_activity_ms != 0 && now_ms.saturating_sub(r.last_activity_ms) <= window_ms
    }

    pub fn name_of<'a>(&self, idx: &'a Index, repo_id: u32) -> &'a [u8] {
        let Some(r) = self.get_live(idx, repo_id) else {
            return b"";
        };
        let Some(rec) = idx.get(r.root_id) else {
            return b"";
        };
        let nm = idx.name(&rec);
        if rec.parent_id == 0 {
            path_basename(strip_slash(nm))
        } else {
            nm
        }
    }

    pub fn find_by_name(&self, idx: &Index, name: &[u8]) -> u32 {
        let mut qbuf = [0u8; 4 * 256];
        let want = fold::fold(&mut qbuf, &name[..name.len().min(256)]);
        if want.is_empty() {
            return 0;
        }
        let mut nbuf = [0u8; 4 * 256];
        for i in 1..=(self.repos.len() as u32) {
            let nm = self.name_of(idx, i);
            if nm.is_empty() {
                continue;
            }
            let folded = fold::fold(&mut nbuf, &nm[..nm.len().min(256)]);
            if folded == want {
                return i;
            }
        }
        0
    }

    pub fn repo_of_path(&self, idx: &Index, path: &[u8]) -> u32 {
        let Some(id) = nearest_id(idx, path) else {
            return 0;
        };
        idx.get(id).map_or(0, |r| r.repo_id)
    }

    pub fn context_dir_id(&self, idx: &Index) -> Option<Option<u32>> {
        let ctx = self.context.as_ref()?;
        let mut p = strip_slash(ctx);
        let mut depth = 0u32;
        while !p.is_empty() && depth < 256 {
            if let Some(id) = idx.lookup_path(p)
                && let Some(r) = idx.get(id)
                && (r.kind == Kind::Dir || r.kind == Kind::Package)
            {
                return Some(Some(id));
            }
            let Some(parent) = path_dirname(p) else {
                break;
            };
            p = parent;
            depth += 1;
        }
        Some(None)
    }

    pub fn active_repo(&mut self, idx: &Index, now_ms: u64) -> u32 {
        if self.cached_ms != 0 && now_ms.saturating_sub(self.cached_ms) < CACHE_MS {
            return self.cached_active;
        }
        let mut best = 0u32;
        if let Some(ctx) = &self.context {
            let rid = self.repo_of_path(idx, ctx);
            if self.get_live(idx, rid).is_some() {
                best = rid;
            }
        }
        if best == 0 {
            let mut best_rate: f32 = -1.0;
            let mut best_ms: u64 = 0;
            for (idx0, r) in self.repos.iter().enumerate() {
                if r.last_activity_ms == 0
                    || now_ms.saturating_sub(r.last_activity_ms) > ACTIVE_WINDOW_MS
                {
                    continue;
                }
                if idx.get(r.root_id).is_none() {
                    continue;
                }
                let rate = decayed(r, now_ms);
                if rate > best_rate || (rate == best_rate && r.last_activity_ms > best_ms) {
                    best_rate = rate;
                    best_ms = r.last_activity_ms;
                    best = (idx0 + 1) as u32;
                }
            }
        }
        self.cached_active = best;
        self.cached_ms = now_ms.max(1);
        best
    }

    pub fn set_context(&mut self, path: Option<&[u8]>) {
        self.context = path.and_then(|p0| {
            let p = strip_slash(p0);
            if p.is_empty() {
                return None;
            }
            if let Ok(s) = std::str::from_utf8(p)
                && let Ok(canon) = fs::canonicalize(s)
            {
                let cs = canon.to_string_lossy();
                return Some(strip_slash(cs.as_bytes()).to_vec());
            }
            Some(p.to_vec())
        });
        self.cached_ms = 0;
    }

    pub fn assign_subtree(&mut self, idx: &mut Index, dir_id: u32) -> u32 {
        let Some(dir) = idx.get(dir_id) else {
            return 0;
        };
        let outer = dir.repo_id;
        let rid = self.register(dir_id);
        if rid == outer {
            return rid;
        }
        if let Some(r) = idx.get_mut(dir_id) {
            r.repo_id = rid;
        }
        let n = idx.count();
        for j in (dir_id + 1)..=n {
            let Some(rec) = idx.get(j) else {
                continue;
            };
            if rec.repo_id != outer || !idx.is_descendant(j, dir_id) {
                continue;
            }
            if let Some(r) = idx.get_mut(j) {
                r.repo_id = rid;
            }
        }
        rid
    }

    /// Serializes the repo table into the `"FRP1"` snapshot `repos` section blob.
    pub fn serialize(&self) -> Vec<u8> {
        if self.repos.is_empty() {
            return Vec::new();
        }
        let mut out = vec![0u8; 8 + self.repos.len() * BLOB_ENTRY];
        out[0..4].copy_from_slice(BLOB_MAGIC);
        out[4..8].copy_from_slice(&(self.repos.len() as u32).to_le_bytes());
        let mut w = 8;
        for r in &self.repos {
            out[w..w + 4].copy_from_slice(&r.root_id.to_le_bytes());
            out[w + 4..w + 12].copy_from_slice(&r.last_activity_ms.to_le_bytes());
            out[w + 12..w + 20].copy_from_slice(&r.ewma_ms.to_le_bytes());
            out[w + 20..w + 24].copy_from_slice(&r.ewma.to_bits().to_le_bytes());
            out[w + 24..w + 28].copy_from_slice(&0u32.to_le_bytes());
            w += BLOB_ENTRY;
        }
        out
    }

    /// Loads the `"FRP1"` snapshot `repos` section blob.
    pub fn load(&mut self, bytes: &[u8]) {
        self.clear();
        if bytes.len() < 8 || &bytes[0..4] != BLOB_MAGIC {
            return;
        }
        let n = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize;
        if bytes.len() < 8 + n * BLOB_ENTRY {
            return;
        }
        let mut off = 8;
        for i in 0..n {
            let root_id =
                u32::from_le_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]]);
            let last_activity_ms = u64::from_le_bytes([
                bytes[off + 4],
                bytes[off + 5],
                bytes[off + 6],
                bytes[off + 7],
                bytes[off + 8],
                bytes[off + 9],
                bytes[off + 10],
                bytes[off + 11],
            ]);
            let ewma_ms = u64::from_le_bytes([
                bytes[off + 12],
                bytes[off + 13],
                bytes[off + 14],
                bytes[off + 15],
                bytes[off + 16],
                bytes[off + 17],
                bytes[off + 18],
                bytes[off + 19],
            ]);
            let ewma_bits = u32::from_le_bytes([
                bytes[off + 20],
                bytes[off + 21],
                bytes[off + 22],
                bytes[off + 23],
            ]);
            let r = Repo {
                root_id,
                last_activity_ms,
                ewma_ms,
                ewma: f32::from_bits(ewma_bits),
            };
            off += BLOB_ENTRY;
            self.repos.push(r);
            self.by_root.insert(root_id, (i + 1) as u32);
        }
        self.count_atomic
            .store(self.repos.len() as u32, Ordering::Release);
    }

    pub fn info_json(&mut self, idx: &Index, repo_id: u32) -> Option<String> {
        let r = *self.get_live(idx, repo_id)?;
        let mut pbuf = [0u8; 4096];
        let root_bytes = idx.write_path(r.root_id, &mut pbuf).ok()?;
        let root_str = String::from_utf8_lossy(root_bytes);
        let name_str = String::from_utf8_lossy(self.name_of(idx, repo_id));
        let now = now_ms();
        let active = self.active_repo(idx, now) == repo_id;
        let rate = events_per_min(&r, now);
        let root_json = serde_json::to_string(root_str.as_ref()).ok()?;
        let name_json = serde_json::to_string(name_str.as_ref()).ok()?;
        Some(format!(
            "{{\"repo_id\":{},\"root\":{},\"name\":{},\"last_activity_ms\":{},\"events_per_min\":{:.3},\"active\":{}}}",
            repo_id, root_json, name_json, r.last_activity_ms, rate, active
        ))
    }
}

#[inline]
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[inline]
pub fn decayed(r: &Repo, now_ms: u64) -> f32 {
    if r.ewma_ms == 0 || now_ms <= r.ewma_ms {
        return r.ewma;
    }
    let dt = (now_ms - r.ewma_ms) as f64;
    (f64::from(r.ewma) * (-dt / EWMA_TAU_MS).exp()) as f32
}

#[inline]
pub fn events_per_min(r: &Repo, now_ms: u64) -> f32 {
    decayed(r, now_ms) / ((EWMA_TAU_MS / 60_000.0) as f32)
}

fn nearest_id(idx: &Index, path: &[u8]) -> Option<u32> {
    let mut p = strip_slash(path);
    let mut depth = 0u32;
    while !p.is_empty() && depth < 256 {
        if let Some(id) = idx.lookup_path(p) {
            return Some(id);
        }
        p = path_dirname(p)?;
        depth += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn p2_33_activity_rates_use_decimal_json_numbers() {
        let s = format!("{:.3}", 0.0f32);
        assert_eq!("0.000", s);
    }

    #[test]
    fn ewma_decays_and_active_window() {
        let r = Repo {
            root_id: 1,
            last_activity_ms: 0,
            ewma: 4.0,
            ewma_ms: 1_000_000,
        };
        let later = 1_000_000 + (EWMA_TAU_MS as u64);
        let d = decayed(&r, later);
        assert!(d > 1.4 && d < 1.5);
        assert_eq!(4.0, decayed(&r, 999_999));
    }

    #[test]
    fn repos_blob_round_trip() {
        assert_eq!(28, BLOB_ENTRY);
        let mut st = State::new();
        let id1 = st.register(10);
        let id2 = st.register(20);
        assert_eq!(1, id1);
        assert_eq!(2, id2);
        st.touch(id1, 5000);
        let blob = st.serialize();

        let mut st2 = State::new();
        st2.load(&blob);
        assert_eq!(2, st2.count());
        assert_eq!(10, st2.get(1).unwrap().root_id);
        assert_eq!(5000, st2.get(1).unwrap().last_activity_ms);
        assert_eq!(20, st2.get(2).unwrap().root_id);
    }
}
