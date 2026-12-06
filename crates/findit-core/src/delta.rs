//! In-RAM delta mutations (`insert`, `remove`, `update_meta`, `rename`) and
//! compaction thresholds (`engine/src/delta.zig`).

use std::time::{SystemTime, UNIX_EPOCH};

use crate::ignore::strip_slash;
use crate::index::{Index, Kind, child_path_hash, path_hash};
use crate::score::{path_basename, path_dirname};

pub const COMPACT_IDLE_MS: u64 = 60_000;
pub const COMPACT_MAX_AGE_MS: u64 = 5 * 60_000;
pub const COMPACT_OPS: u32 = 50_000;
pub const APPLY_BATCH: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum FsEventOp {
    Created = 0,
    Removed = 1,
    Modified = 2,
    RenamedFrom = 3,
    RenamedTo = 4,
    DirChanged = 5,
    MustRescan = 6,
}

#[derive(Debug, Clone)]
pub struct FsEvent<'a> {
    pub root_id: u32,
    pub op: FsEventOp,
    pub path: &'a [u8],
    pub event_id: u64,
    pub inode: u64,
    pub volume_id: u32,
    pub is_dir: bool,
    pub refresh_source: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct NewRecord<'a> {
    pub parent_path: &'a [u8],
    pub name: &'a [u8],
    pub kind: Kind,
    pub flags: u8,
    pub size: u64,
    pub mtime_ns: i64,
    pub inode: u64,
    pub volume_id: u32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    pub ops_since_compact: u32,
    pub inserts: u32,
    pub tombstones: u32,
    pub updates: u32,
    pub last_apply_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeltaError {
    ParentNotIndexed,
}

#[derive(Debug, Clone, Default)]
pub struct Delta {
    pub stats: Stats,
    pub last_op_ms: u64,
    pub dirty_since_ms: u64,
}

#[inline]
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl Delta {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn touch(&mut self) {
        let now = now_ms();
        if self.stats.ops_since_compact == 0 {
            self.dirty_since_ms = now;
        }
        self.stats.ops_since_compact += 1;
        self.last_op_ms = now;
    }

    pub fn compact_due(&self, now: u64) -> bool {
        self.stats.ops_since_compact > 0
            && (self.stats.ops_since_compact >= COMPACT_OPS
                || now.saturating_sub(self.last_op_ms) >= COMPACT_IDLE_MS
                || now.saturating_sub(self.dirty_since_ms) >= COMPACT_MAX_AGE_MS)
    }

    #[inline]
    pub fn ops_since_compact(&self) -> u32 {
        self.stats.ops_since_compact
    }

    /// Inserts a record not in the snapshot into `idx`. Returns its `file_id`.
    pub fn insert(&mut self, idx: &mut Index, rec: NewRecord<'_>) -> Result<u32, DeltaError> {
        let parent = idx
            .lookup_path(rec.parent_path)
            .ok_or(DeltaError::ParentNotIndexed)?;
        let h = child_path_hash(rec.parent_path, rec.name);
        let id = idx.add_record_full(
            parent,
            rec.name,
            rec.kind,
            rec.flags,
            rec.size,
            rec.mtime_ns,
            rec.inode,
            h,
        );
        if let Some(pr) = idx.get(parent)
            && pr.repo_id != 0
            && let Some(nr) = idx.get_mut(id)
        {
            nr.repo_id = pr.repo_id;
        }
        idx.clear_scratch();
        idx.emit_own_keys(rec.name);
        idx.emit_ancestor_token_keys(parent);
        idx.flush_scratch(id);
        self.stats.inserts += 1;
        self.touch();
        Ok(id)
    }

    /// Tombstones whatever lives at `path` (snapshot record or delta record).
    pub fn remove(&mut self, idx: &mut Index, path: &[u8]) -> bool {
        let removed = self.remove_deferred(idx, path);
        if removed {
            idx.flush_tombstones();
        }
        removed
    }

    pub fn remove_deferred(&mut self, idx: &mut Index, path: &[u8]) -> bool {
        let Some(id) = idx.lookup_path(path) else {
            return false;
        };
        idx.tombstone_deferred(id);
        self.stats.tombstones += 1;
        self.touch();
        true
    }

    /// Updates `size` and `mtime_ns` for the record at `path`.
    pub fn update_meta(&mut self, idx: &mut Index, path: &[u8], size: u64, mtime_ns: i64) -> bool {
        let Some(id) = idx.lookup_path(path) else {
            return false;
        };
        let Some(r) = idx.get_mut(id) else {
            return false;
        };
        r.size = size;
        r.mtime_ns = mtime_ns;
        let kind = r.kind;
        if kind == Kind::File || kind == Kind::Package {
            idx.push_recent(id, mtime_ns);
        }
        self.stats.updates += 1;
        self.touch();
        true
    }

    /// Renames in place when `old_path` and `new_path` share a parent.
    pub fn rename(&mut self, idx: &mut Index, old_path: &[u8], new_path: &[u8]) -> bool {
        let old_p = strip_slash(old_path);
        let new_p = strip_slash(new_path);
        let Some(old_dir) = path_dirname(old_p) else {
            return false;
        };
        let Some(new_dir) = path_dirname(new_p) else {
            return false;
        };
        if old_dir != new_dir {
            return false;
        }
        let Some(id) = idx.lookup_path(old_p) else {
            return false;
        };
        let new_name = path_basename(new_p);
        if new_name.is_empty() {
            return false;
        }
        let Some(cur) = idx.get(id) else {
            return false;
        };
        if let Some(victim) = idx.lookup_path(new_p)
            && victim != id
        {
            idx.tombstone(victim);
            self.stats.tombstones += 1;
        }
        if cur.kind != Kind::Dir && cur.kind != Kind::Package {
            let new_flags = if new_name[0] == b'.' {
                cur.flags | 1
            } else {
                cur.flags & !1u8
            };
            idx.tombstone(id);
            let new_id = idx.add_record_full(
                cur.parent_id,
                new_name,
                cur.kind,
                new_flags,
                cur.size,
                cur.mtime_ns,
                cur.inode,
                path_hash(new_p),
            );
            if let Some(nr) = idx.get_mut(new_id) {
                nr.repo_id = cur.repo_id;
            }
            idx.clear_scratch();
            idx.emit_own_keys(new_name);
            idx.emit_ancestor_token_keys(cur.parent_id);
            idx.flush_scratch(new_id);
            self.stats.updates += 1;
            self.touch();
            return true;
        }

        let (nm_off, nm_len) = idx.intern_name(new_name);
        let parent_id = {
            let Some(r) = idx.get_mut(id) else {
                return false;
            };
            r.name_off = nm_off;
            r.name_len = nm_len;
            if new_name[0] == b'.' {
                r.flags |= 1;
            } else {
                r.flags &= !1u8;
            }
            r.parent_id
        };
        idx.clear_scratch();
        idx.emit_own_keys(new_name);
        idx.emit_ancestor_token_keys(parent_id);
        idx.flush_scratch(id);

        let old_h = path_hash(old_p);
        if idx.path_map.get(&old_h) == Some(&id) {
            idx.path_map.remove(&old_h);
        }
        idx.path_map.insert(path_hash(new_p), id);
        idx.refresh_subtree(id);
        self.stats.updates += 1;
        self.touch();
        true
    }
}
