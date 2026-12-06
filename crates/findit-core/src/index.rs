//! Index storage: immutable snapshot view plus in-RAM delta (`engine/src/index.zig`).

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::Arc;

use xxhash_rust::xxh64::{Xxh64, xxh64};

use crate::ignore::strip_slash;
use crate::score::path_basename;
use crate::snapshot::{self, View};
use crate::text::tokenize;
use crate::varint;

/// Checked streaming snapshot source: no decoded-list allocation or zero-fill.
struct EncodedPostings<'a> {
    bytes: &'a [u8],
    remaining: u32,
    previous: u32,
    started: bool,
}

impl<'a> EncodedPostings<'a> {
    fn new(bytes: &'a [u8]) -> Result<Self, varint::DecodeError> {
        let head = varint::decode(bytes)?;
        let bytes = &bytes[head.len..];
        if head.value as usize > bytes.len() {
            return Err(varint::DecodeError::Malformed);
        }
        Ok(Self {
            bytes,
            remaining: head.value,
            previous: 0,
            started: false,
        })
    }

    #[inline]
    fn next_id(&mut self) -> Result<Option<u32>, varint::DecodeError> {
        if self.remaining == 0 {
            return Ok(None);
        }
        let gap = match self.bytes.first() {
            Some(&byte) if byte < 0x80 => {
                self.bytes = &self.bytes[1..];
                u32::from(byte)
            }
            Some(_) => {
                let decoded = varint::decode(self.bytes)?;
                self.bytes = &self.bytes[decoded.len..];
                decoded.value
            }
            None => return Err(varint::DecodeError::Malformed),
        };
        if self.started && gap == 0 {
            return Err(varint::DecodeError::Malformed);
        }
        let id = self
            .previous
            .checked_add(gap)
            .ok_or(varint::DecodeError::Malformed)?;
        self.previous = id;
        self.started = true;
        self.remaining -= 1;
        Ok(Some(id))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum Kind {
    #[default]
    Unknown = 0,
    File = 1,
    Dir = 2,
    Symlink = 3,
    Package = 4,
}

impl Kind {
    #[inline]
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Kind::Unknown),
            1 => Some(Kind::File),
            2 => Some(Kind::Dir),
            3 => Some(Kind::Symlink),
            4 => Some(Kind::Package),
            _ => None,
        }
    }

    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Kind::Unknown => "unknown",
            Kind::File => "file",
            Kind::Dir => "dir",
            Kind::Symlink => "symlink",
            Kind::Package => "package",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Record {
    pub parent_id: u32,
    pub name_off: u32,
    pub name_len: u16,
    pub kind: Kind,
    pub flags: u8,
    pub repo_id: u32,
    pub size: u64,
    pub mtime_ns: i64,
    pub inode: u64,
}

pub const DELTA_NAME_BIT: u32 = 1 << 31;
pub const RECENTS_CAP: usize = 30;
pub const RECENTS_KEEP: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RecentEntry {
    pub id: u32,
    pub mtime_ns: i64,
}

#[inline]
pub fn path_hash(path: &[u8]) -> u64 {
    xxh64(strip_slash(path), 0)
}

#[inline]
pub fn child_path_hash(dir: &[u8], name: &[u8]) -> u64 {
    let mut h = Xxh64::new(0);
    let d = strip_slash(dir);
    h.update(d);
    if d != b"/" {
        h.update(b"/");
    }
    h.update(name);
    h.digest()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathError {
    NoSpaceLeft,
}

/// Multiplicative hasher for the integer-keyed maps below. `std`'s SipHash
/// (`RandomState`) was 43% of the indexer thread's time on a 570k-file walk;
/// Zig's `AutoHashMap` hashes `u32` keys with Wyhash in a few instructions.
/// Deterministic, so map behaviour never depends on process randomness
/// (nothing iterates these maps unsorted into an output).
#[derive(Default, Clone, Copy)]
pub struct IntHasher(u64);

impl Hasher for IntHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.write_u64(u64::from(b));
        }
    }
    #[inline]
    fn write_u64(&mut self, v: u64) {
        // splitmix64 finaliser: full-avalanche, so low bits are usable as the
        // table index even for sequential keys.
        let mut z = self.0.wrapping_add(v).wrapping_add(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        self.0 = z ^ (z >> 31);
    }
    #[inline]
    fn write_u32(&mut self, v: u32) {
        self.write_u64(u64::from(v));
    }
    #[inline]
    fn write_u16(&mut self, v: u16) {
        self.write_u64(u64::from(v));
    }
}

pub type IntMap<K, V> = HashMap<K, V, BuildHasherDefault<IntHasher>>;
pub type IntSet<K> = std::collections::HashSet<K, BuildHasherDefault<IntHasher>>;

const POSTING_CACHE_KEYS: usize = 256;
const POSTING_CACHE_IDS: usize = (8 << 20) / std::mem::size_of::<u32>();

/// Only immutable snapshot ids are cached. Mutable layers and tombstones are
/// applied after every lookup; the cache is owned by its snapshot view.
#[derive(Default)]
pub(crate) struct PostingCache {
    lists: IntMap<u64, (u64, Vec<u32>)>,
    clock: u64,
    ids: usize,
}

impl PostingCache {
    #[cfg(test)]
    pub(crate) fn cached_keys(&self) -> Vec<u64> {
        let mut keys: Vec<_> = self.lists.keys().copied().collect();
        keys.sort_unstable();
        keys
    }

    fn get_or_decode(&mut self, key: u64, bytes: &[u8]) -> Option<&[u32]> {
        self.clock = self.clock.wrapping_add(1);
        if !self.lists.contains_key(&key) {
            let mut source = EncodedPostings::new(bytes).ok()?;
            let count = source.remaining as usize;
            if count > POSTING_CACHE_IDS {
                return None;
            }
            let mut ids = Vec::with_capacity(count);
            while let Some(id) = source.next_id().ok()? {
                ids.push(id);
            }
            while self.lists.len() >= POSTING_CACHE_KEYS
                || self.ids + ids.capacity() > POSTING_CACHE_IDS
            {
                let oldest = *self.lists.iter().min_by_key(|(_, (age, _))| age)?.0;
                self.ids -= self.lists.remove(&oldest)?.1.capacity();
            }
            self.ids += ids.capacity();
            self.lists.insert(key, (self.clock, ids));
        }
        let (age, ids) = self.lists.get_mut(&key)?;
        *age = self.clock;
        Some(ids)
    }
}

/// Growable bitset of tombstoned ids, the Rust shape of `index.zig`'s
/// `DynamicBitSet dead`. `contains` is O(1) and allocation-free, which matters
/// because every posting merge tests every id.
#[derive(Debug, Clone, Default)]
pub struct DeadSet {
    words: Vec<u64>,
}

impl DeadSet {
    #[inline]
    pub fn contains(&self, id: u32) -> bool {
        self.words
            .get((id >> 6) as usize)
            .is_some_and(|w| w & (1u64 << (id & 63)) != 0)
    }

    /// Returns true when `id` was not set before.
    pub fn insert(&mut self, id: u32) -> bool {
        let w = (id >> 6) as usize;
        if w >= self.words.len() {
            self.words.resize(w + 1, 0);
        }
        let bit = 1u64 << (id & 63);
        let was = self.words[w] & bit != 0;
        self.words[w] |= bit;
        !was
    }

    pub fn clear(&mut self) {
        self.words.clear();
    }

    pub fn is_empty(&self) -> bool {
        self.words.iter().all(|&w| w == 0)
    }

    pub fn iter(&self) -> impl Iterator<Item = u32> + '_ {
        self.words.iter().enumerate().flat_map(|(wi, &w)| {
            let mut bits = w;
            std::iter::from_fn(move || {
                if bits == 0 {
                    return None;
                }
                let t = bits.trailing_zeros();
                bits &= bits - 1;
                Some((wi as u32) << 6 | t)
            })
        })
    }
}

pub struct Index {
    pub snap: View,
    pub records: Vec<Record>,
    pub names: Vec<u8>,
    pub tri: IntMap<u32, Vec<u32>>,
    pub bi: IntMap<u16, Vec<u32>>,
    pub patches: IntMap<u32, Record>,
    /// Tombstoned ids (`index.zig` `dead: DynamicBitSet`).
    pub dead: DeadSet,
    pub dead_count: u32,
    pub path_map: IntMap<u64, u32>,
    pub recents: Vec<RecentEntry>,
    /// Ids in `recents`. `drop_recent` returns immediately when the id was never
    /// recent, which is every new file during a walk (the linear scan was 12% of
    /// the indexer).
    recent_ids: HashSet<u32, BuildHasherDefault<IntHasher>>,
    pub recents_floor: i64,
    pub recents_dirty: bool,
    /// In-memory revision for a yielding recent-list rebuild. Never persisted.
    recents_revision: u64,
    pub pending_sweep_from: u32,
    pub file_count: u32,
    pub dir_count: u32,
    pub package_count: u32,
    pub symlink_count: u32,
    pub posting_count: u64,
    pub tri_postings: u64,
    pub bi_postings: u64,
    /// Distinct folded basename tokens, enabled only by the dev CLI's stats mode.
    pub token_set: Option<HashSet<Vec<u8>>>,
    pub frozen: Option<Arc<Index>>,
    pub name_base: u32,
    pub tri_scratch: Vec<u32>,
    pub bi_scratch: Vec<u16>,
}

/// One borrowed snapshot backing for a sequence of merged posting lookups.
pub struct PostingReader<'a> {
    index: &'a Index,
    snapshot: snapshot::PostingView<'a>,
}

impl PostingReader<'_> {
    pub fn tri_merged_into(&self, key: u32, out: &mut Vec<u32>) {
        let snap_bytes = self.snapshot.tri_bytes(key);
        let frozen_slice = self
            .index
            .frozen
            .as_ref()
            .and_then(|f| f.tri.get(&key))
            .map_or(&[][..], Vec::as_slice);
        let delta_slice = self.index.tri.get(&key).map_or(&[][..], Vec::as_slice);
        self.merge_cached(u64::from(key), snap_bytes, frozen_slice, delta_slice, out);
    }

    pub fn bi_merged_into(&self, key: u16, out: &mut Vec<u32>) {
        let snap_bytes = self.snapshot.bi_bytes(key);
        let frozen_slice = self
            .index
            .frozen
            .as_ref()
            .and_then(|f| f.bi.get(&key))
            .map_or(&[][..], Vec::as_slice);
        let delta_slice = self.index.bi.get(&key).map_or(&[][..], Vec::as_slice);
        self.merge_cached(
            (1 << 32) | u64::from(key),
            snap_bytes,
            frozen_slice,
            delta_slice,
            out,
        );
    }

    /// Bulk readers merge without evicting postings warmed by searches.
    pub fn tri_merged_uncached(&self, key: u32, out: &mut Vec<u32>) {
        let bytes = self.snapshot.tri_bytes(key);
        let frozen = self
            .index
            .frozen
            .as_ref()
            .and_then(|f| f.tri.get(&key))
            .map_or(&[][..], Vec::as_slice);
        let delta = self.index.tri.get(&key).map_or(&[][..], Vec::as_slice);
        self.index.merge_encoded(bytes, frozen, delta, out);
    }

    /// Bulk readers merge without evicting postings warmed by searches.
    pub fn bi_merged_uncached(&self, key: u16, out: &mut Vec<u32>) {
        let bytes = self.snapshot.bi_bytes(key);
        let frozen = self
            .index
            .frozen
            .as_ref()
            .and_then(|f| f.bi.get(&key))
            .map_or(&[][..], Vec::as_slice);
        let delta = self.index.bi.get(&key).map_or(&[][..], Vec::as_slice);
        self.index.merge_encoded(bytes, frozen, delta, out);
    }

    fn merge_cached(&self, key: u64, bytes: &[u8], f: &[u32], d: &[u32], out: &mut Vec<u32>) {
        // Tiny/absent postings cost less to stream than to lock and cache.
        if bytes.len() >= 64 {
            let mut cache = self.index.snap.postings.lock().unwrap();
            if let Some(ids) = cache.get_or_decode(key, bytes) {
                out.clear();
                out.reserve(ids.len() + f.len() + d.len());
                self.index.merge_three(ids, f, d, out);
                return;
            }
        }
        self.index.merge_encoded(bytes, f, d, out);
    }
}

impl Default for Index {
    fn default() -> Self {
        Self::new()
    }
}

impl Index {
    pub fn new() -> Self {
        Self {
            snap: View::empty(),
            records: Vec::new(),
            names: Vec::new(),
            tri: IntMap::default(),
            bi: IntMap::default(),
            patches: IntMap::default(),
            dead: DeadSet::default(),
            dead_count: 0,
            path_map: IntMap::default(),
            recents: Vec::with_capacity(RECENTS_KEEP),
            recent_ids: HashSet::default(),
            recents_floor: i64::MIN,
            recents_dirty: false,
            recents_revision: 0,
            pending_sweep_from: 0,
            file_count: 0,
            dir_count: 0,
            package_count: 0,
            symlink_count: 0,
            posting_count: 0,
            tri_postings: 0,
            bi_postings: 0,
            token_set: None,
            frozen: None,
            name_base: 0,
            tri_scratch: Vec::new(),
            bi_scratch: Vec::new(),
        }
    }

    fn free_delta(&mut self) {
        self.tri.clear();
        self.bi.clear();
        self.records.clear();
        self.names.clear();
        self.patches.clear();
        self.dead.clear();
        self.dead_count = 0;
        self.path_map.clear();
    }

    pub fn publish_snapshot(&mut self, view: View) {
        self.recents_revision = self.recents_revision.wrapping_add(1);
        if let Some(f) = self.frozen.take() {
            for (&id, p) in &mut self.patches {
                if (p.name_off & DELTA_NAME_BIT) == 0 {
                    continue;
                }
                if (p.name_off & !DELTA_NAME_BIT) >= self.name_base {
                    continue;
                }
                if let Some(sr) = view.record(id) {
                    p.name_off = sr.name_off;
                    p.name_len = sr.name_len;
                }
            }
            self.file_count = view
                .file_count
                .wrapping_add(self.file_count.wrapping_sub(f.file_count));
            self.dir_count = view
                .dir_count
                .wrapping_add(self.dir_count.wrapping_sub(f.dir_count));
            self.package_count = view
                .package_count
                .wrapping_add(self.package_count.wrapping_sub(f.package_count));
            self.symlink_count = view
                .symlink_count
                .wrapping_add(self.symlink_count.wrapping_sub(f.symlink_count));
            self.tri_postings = view.tri_postings + self.tri_postings.wrapping_sub(f.tri_postings);
            self.bi_postings = view.bi_postings + self.bi_postings.wrapping_sub(f.bi_postings);
            self.posting_count = self.tri_postings + self.bi_postings;
            self.snap = view;
            if self.names.is_empty() {
                self.name_base = 0;
            }
            return;
        }
        self.free_delta();
        self.file_count = view.file_count;
        self.dir_count = view.dir_count;
        self.package_count = view.package_count;
        self.symlink_count = view.symlink_count;
        self.tri_postings = view.tri_postings;
        self.bi_postings = view.bi_postings;
        self.posting_count = view.tri_postings + view.bi_postings;
        self.recents.clear();
        self.recent_ids.clear();
        self.recents_floor = i64::MIN;
        for r in view.recents().into_iter().take(RECENTS_KEEP) {
            self.recent_ids.insert(r.id);
            self.recents.push(r);
        }
        if let Some(last) = self.recents.last() {
            self.recents_floor = last.mtime_ns;
        }
        self.snap = view;
        self.update_recents_dirty();
    }

    pub fn swap_snapshot_view(&mut self, view: View) {
        self.snap = view;
    }

    pub fn clear(&mut self) {
        self.frozen = None;
        self.name_base = 0;
        self.publish_snapshot(View::empty());
    }

    /// Moves the delta into an attached `frozen` layer in O(1) (`engine/src/index.zig:freeze`).
    pub fn freeze(&mut self) {
        self.refresh_recents();
        if self.frozen.is_some() {
            self.unfreeze();
        }
        let next_name_base = self.name_base.wrapping_add(self.names.len() as u32);
        let f = Arc::new(Index {
            snap: self.snap.clone(),
            records: std::mem::take(&mut self.records),
            names: std::mem::take(&mut self.names),
            tri: std::mem::take(&mut self.tri),
            bi: std::mem::take(&mut self.bi),
            patches: std::mem::take(&mut self.patches),
            dead: std::mem::take(&mut self.dead),
            dead_count: self.dead_count,
            path_map: std::mem::take(&mut self.path_map),
            recents: self.recents.clone(),
            recent_ids: self.recent_ids.clone(),
            recents_floor: self.recents_floor,
            recents_dirty: self.recents_dirty,
            recents_revision: self.recents_revision,
            pending_sweep_from: 0,
            file_count: self.file_count,
            dir_count: self.dir_count,
            package_count: self.package_count,
            symlink_count: self.symlink_count,
            posting_count: self.posting_count,
            tri_postings: self.tri_postings,
            bi_postings: self.bi_postings,
            token_set: None,
            frozen: None,
            name_base: self.name_base,
            tri_scratch: Vec::new(),
            bi_scratch: Vec::new(),
        });
        self.name_base = next_name_base;
        self.dead_count = 0;
        self.frozen = Some(f);
    }

    /// Merges the attached `frozen` layer back into the live delta (`engine/src/index.zig:unfreeze`).
    /// All external frozen-layer readers must be dropped before merging.
    pub fn unfreeze(&mut self) {
        let Some(f) = self.frozen.take() else {
            return;
        };
        let mut f = match Arc::try_unwrap(f) {
            Ok(f) => f,
            Err(f) => {
                self.frozen = Some(f);
                panic!("cannot unfreeze while a snapshot reader is active");
            }
        };
        f.records.append(&mut self.records);
        f.names.append(&mut self.names);
        for (k, ids) in std::mem::take(&mut self.tri) {
            let entry = f.tri.entry(k).or_default();
            for id in ids {
                insert_sorted(entry, id);
            }
        }
        for (k, ids) in std::mem::take(&mut self.bi) {
            let entry = f.bi.entry(k).or_default();
            for id in ids {
                insert_sorted(entry, id);
            }
        }
        for (k, v) in std::mem::take(&mut self.patches) {
            f.patches.insert(k, v);
        }
        for (k, v) in std::mem::take(&mut self.path_map) {
            f.path_map.insert(k, v);
        }
        for id in std::mem::take(&mut self.dead).iter() {
            if f.dead.insert(id) {
                f.dead_count += 1;
            }
        }
        self.records = f.records;
        self.names = f.names;
        self.tri = f.tri;
        self.bi = f.bi;
        self.patches = f.patches;
        self.dead = f.dead;
        self.dead_count = f.dead_count;
        self.path_map = f.path_map;
        self.name_base = f.name_base;
    }

    #[inline]
    pub fn base(&self) -> u32 {
        self.snap.count()
    }

    #[inline]
    pub fn frozen_end(&self) -> u32 {
        match &self.frozen {
            Some(f) => self.snap.count() + (f.records.len() as u32),
            None => self.snap.count(),
        }
    }

    #[inline]
    pub fn count(&self) -> u32 {
        self.frozen_end() + (self.records.len() as u32)
    }

    #[inline]
    pub fn live_count(&self) -> u32 {
        self.file_count + self.dir_count + self.package_count + self.symlink_count
    }

    #[inline]
    pub fn delta_count(&self) -> u32 {
        self.count() - self.base()
    }

    #[inline]
    pub fn is_dead(&self, id: u32) -> bool {
        if self.dead.contains(id) {
            return true;
        }
        if let Some(f) = &self.frozen {
            return f.is_dead(id);
        }
        false
    }

    /// A reader that resolves the snapshot's record and name sections once.
    /// Loops that touch many records (filters, ancestor walks, path writes)
    /// should hold one instead of calling the `Index` accessors per record.
    #[inline]
    pub fn reader(&self) -> Reader<'_> {
        let (snap_records, snap_names) = self.snap.record_sections();
        Reader {
            idx: self,
            snap_records,
            snap_names,
        }
    }

    pub fn get_raw(&self, id: u32) -> Option<Record> {
        self.get_raw_with(id, |id| self.snap.record(id))
    }

    pub fn get(&self, id: u32) -> Option<Record> {
        let r = self.get_raw(id)?;
        if r.kind == Kind::Unknown || self.is_dead(id) {
            return None;
        }
        Some(r)
    }

    /// Shared by [`Index::get_raw`] and [`Reader::get_raw`]; `snap` reads a
    /// snapshot record. Resolving the snapshot backing is the caller's choice:
    /// once per call here, once per reader there.
    #[inline(always)]
    fn get_raw_with(&self, id: u32, snap: impl FnOnce(u32) -> Option<Record>) -> Option<Record> {
        if id == 0 || id > self.count() {
            return None;
        }
        let fe = self.frozen_end();
        if id <= fe {
            if let Some(&p) = self.patches.get(&id) {
                return Some(p);
            }
            if let Some(f) = &self.frozen {
                return f.get_raw(id);
            }
            return snap(id);
        }
        Some(self.records[(id - fe - 1) as usize])
    }

    #[inline]
    fn name_with<'a>(&'a self, r: &Record, snap_names: impl FnOnce() -> &'a [u8]) -> &'a [u8] {
        if (r.name_off & DELTA_NAME_BIT) != 0 {
            let off = r.name_off & !DELTA_NAME_BIT;
            if off < self.name_base {
                if let Some(f) = &self.frozen {
                    return f.name(r);
                }
                return b"";
            }
            let p = (off - self.name_base) as usize;
            return &self.names[p..p + (r.name_len as usize)];
        }
        let off = r.name_off as usize;
        &snap_names()[off..off + (r.name_len as usize)]
    }

    pub fn get_mut(&mut self, id: u32) -> Option<&mut Record> {
        if id == 0 || id > self.count() {
            return None;
        }
        let fe = self.frozen_end();
        if id <= fe {
            let src = self.get_raw(id)?;
            return Some(self.patches.entry(id).or_insert(src));
        }
        Some(&mut self.records[(id - fe - 1) as usize])
    }

    pub fn name<'a>(&'a self, r: &Record) -> &'a [u8] {
        self.name_with(r, || self.snap.names())
    }

    pub fn name_of(&self, id: u32) -> &[u8] {
        let Some(r) = self.get_raw(id) else {
            return b"";
        };
        self.name(&r)
    }

    pub fn intern_name(&mut self, raw_name: &[u8]) -> (u32, u16) {
        let nlen = raw_name.len().min(u16::MAX as usize) as u16;
        let off = self.name_base.wrapping_add(self.names.len() as u32);
        self.names.extend_from_slice(&raw_name[..nlen as usize]);
        (off | DELTA_NAME_BIT, nlen)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn add_record_full(
        &mut self,
        parent_id: u32,
        raw_name: &[u8],
        kind: Kind,
        flags: u8,
        size: u64,
        mtime_ns: i64,
        inode: u64,
        path_hash_in: u64,
    ) -> u32 {
        let (off, len) = self.intern_name(raw_name);
        let id = self.count() + 1;
        self.records.push(Record {
            parent_id,
            name_off: off,
            name_len: len,
            kind,
            flags,
            repo_id: 0,
            size,
            mtime_ns,
            inode,
        });
        let mut h = path_hash_in;
        if h == 0 {
            let mut buf = [0u8; 4096];
            if let Ok(p) = self.write_path(id, &mut buf) {
                h = path_hash(p);
            }
        }
        if h != 0 {
            self.path_map.insert(h, id);
        }
        match kind {
            Kind::File => self.file_count += 1,
            Kind::Dir => self.dir_count += 1,
            Kind::Package => self.package_count += 1,
            Kind::Symlink => self.symlink_count += 1,
            Kind::Unknown => {}
        }
        if kind == Kind::File || kind == Kind::Package {
            self.push_recent(id, mtime_ns);
        }
        id
    }

    pub fn add_record(
        &mut self,
        parent_id: u32,
        raw_name: &[u8],
        kind: Kind,
        flags: u8,
        size: u64,
        mtime_ns: i64,
    ) -> u32 {
        self.add_record_full(parent_id, raw_name, kind, flags, size, mtime_ns, 0, 0)
    }

    pub fn push_recent(&mut self, id: u32, mtime_ns: i64) {
        self.recents_revision = self.recents_revision.wrapping_add(1);
        self.drop_recent(id);
        if self.recents.len() == RECENTS_KEEP {
            let tail = self.recents[self.recents.len() - 1].mtime_ns;
            if tail >= mtime_ns {
                self.recents_floor = self.recents_floor.max(mtime_ns);
                self.update_recents_dirty();
                return;
            }
            self.recents_floor = self.recents_floor.max(tail);
            if let Some(old) = self.recents.pop() {
                self.recent_ids.remove(&old.id);
            }
        }
        let mut pos = self.recents.len();
        while pos > 0 && self.recents[pos - 1].mtime_ns < mtime_ns {
            pos -= 1;
        }
        self.recents.insert(pos, RecentEntry { id, mtime_ns });
        self.recent_ids.insert(id);
        self.update_recents_dirty();
    }

    pub fn remove_recent(&mut self, id: u32) {
        self.recents_revision = self.recents_revision.wrapping_add(1);
        self.drop_recent(id);
        self.update_recents_dirty();
    }

    fn drop_recent(&mut self, id: u32) {
        if !self.recent_ids.remove(&id) {
            return;
        }
        if let Some(pos) = self.recents.iter().position(|r| r.id == id) {
            self.recents.remove(pos);
        }
    }

    pub fn recent_list(&self) -> &[RecentEntry] {
        &self.recents[..self.exact_recents().min(RECENTS_CAP)]
    }

    pub fn exact_recent_list(&self) -> &[RecentEntry] {
        &self.recents[..self.exact_recents()]
    }

    fn exact_recents(&self) -> usize {
        self.recents
            .iter()
            .take_while(|r| r.mtime_ns >= self.recents_floor)
            .count()
    }

    fn update_recents_dirty(&mut self) {
        self.recents_dirty = self.recents_floor != i64::MIN && self.exact_recents() < RECENTS_CAP;
    }

    pub fn recents_revision(&self) -> u64 {
        self.recents_revision
    }

    /// Publish a complete ascending-id rebuild only if no relevant mutation
    /// occurred while its caller yielded. The caller uses push_recent on a
    /// temporary empty Index to retain the original ordering and floor rules.
    pub fn install_recents_if_unchanged(&mut self, revision: u64, rebuilt: &mut Index) -> bool {
        if self.recents_revision != revision {
            return false;
        }
        self.recents = std::mem::take(&mut rebuilt.recents);
        self.recent_ids = std::mem::take(&mut rebuilt.recent_ids);
        self.recents_floor = rebuilt.recents_floor;
        self.recents_dirty = false;
        self.recents_revision = self.recents_revision.wrapping_add(1);
        true
    }

    pub fn refresh_recents(&mut self) {
        if !self.recents_dirty {
            return;
        }
        self.recents_revision = self.recents_revision.wrapping_add(1);
        self.recents.clear();
        self.recent_ids.clear();
        self.recents_floor = i64::MIN;
        let total = self.count();
        for id in 1..=total {
            if let Some(r) = self.get(id)
                && (r.kind == Kind::File || r.kind == Kind::Package)
            {
                self.push_recent(id, r.mtime_ns);
            }
        }
        self.recents_dirty = false;
    }

    fn mark_dead(&mut self, id: u32) {
        if self.is_dead(id) {
            return;
        }
        if let Some(r) = self.get_raw(id) {
            match r.kind {
                Kind::File => self.file_count = self.file_count.saturating_sub(1),
                Kind::Dir => self.dir_count = self.dir_count.saturating_sub(1),
                Kind::Package => self.package_count = self.package_count.saturating_sub(1),
                Kind::Symlink => self.symlink_count = self.symlink_count.saturating_sub(1),
                Kind::Unknown => {}
            }
        }
        self.dead.insert(id);
        self.dead_count += 1;
        self.remove_recent(id);
    }

    pub fn tombstone(&mut self, id: u32) {
        self.tombstone_deferred(id);
        self.flush_tombstones();
    }

    pub fn tombstone_deferred(&mut self, id: u32) {
        let Some(r) = self.get(id) else {
            return;
        };
        let is_dir = r.kind == Kind::Dir || r.kind == Kind::Package;
        self.mark_dead(id);
        if !is_dir {
            return;
        }
        if self.pending_sweep_from == 0 || id + 1 < self.pending_sweep_from {
            self.pending_sweep_from = id + 1;
        }
    }

    pub fn flush_tombstones(&mut self) {
        let from = self.pending_sweep_from;
        if from == 0 {
            return;
        }
        self.pending_sweep_from = 0;
        let n = self.count();
        for j in from..=n {
            let Some(c) = self.get_raw(j) else {
                continue;
            };
            if c.kind == Kind::Unknown || self.is_dead(j) {
                continue;
            }
            if c.parent_id != 0 && self.is_dead(c.parent_id) {
                self.mark_dead(j);
            }
        }
    }

    pub fn is_descendant(&self, id: u32, ancestor: u32) -> bool {
        let mut cur = id;
        let mut depth = 0u32;
        while cur != 0 && depth < 256 {
            if cur == ancestor {
                return true;
            }
            let Some(r) = self.get_raw(cur) else {
                return false;
            };
            cur = r.parent_id;
            depth += 1;
        }
        false
    }

    pub fn refresh_subtree(&mut self, dir_id: u32) {
        let n = self.count();
        let mut buf = [0u8; 4096];
        for j in dir_id..=n {
            let Some(record) = self.get(j) else {
                continue;
            };
            if !self.is_descendant(j, dir_id) {
                continue;
            }
            if let Ok(p) = self.write_path(j, &mut buf) {
                self.path_map.insert(path_hash(p), j);
            }
            self.clear_scratch();
            self.emit_ancestor_token_keys(record.parent_id);
            self.flush_scratch(j);
        }
    }

    // ---- keys / postings -------------------------------------------------

    pub fn emit_keys(&mut self, folded: &[u8], bigrams: bool) {
        tokenize::emit_keys(folded, bigrams, &mut self.tri_scratch, &mut self.bi_scratch);
    }

    pub fn emit_token_keys(&mut self, raw: &[u8]) {
        tokenize::emit_token_keys(raw, &mut self.tri_scratch, &mut self.bi_scratch);
    }

    /// `index.zig:trackTokens`: truncate each raw token before folding.
    pub fn track_tokens(&mut self, raw: &[u8]) {
        let Some(tokens) = &mut self.token_set else {
            return;
        };
        let mut buf = [0; 4 * 512];
        for token in tokenize::TokenIter::init(raw) {
            let folded = crate::text::fold::fold(&mut buf, &token[..token.len().min(512)]);
            if !tokens.contains(folded) {
                tokens.insert(folded.to_vec());
            }
        }
    }

    pub fn emit_own_keys(&mut self, raw_name: &[u8]) {
        let mut fbuf = [0u8; 4 * 1024];
        let folded = crate::text::fold::fold(&mut fbuf, &raw_name[..raw_name.len().min(1024)]);
        self.emit_keys(folded, true);
        self.emit_token_keys(raw_name);
        tokenize::emit_acronym_keys(&mut self.tri_scratch, raw_name);
    }

    pub fn emit_ancestor_token_keys(&mut self, id: u32) {
        let mut cur = id;
        let mut depth = 0u32;
        while cur != 0 && depth < 256 {
            let Some(r) = self.get_raw(cur) else {
                break;
            };
            let nm_owned = {
                let raw_nm = self.name(&r);
                if r.parent_id == 0 {
                    path_basename(strip_slash(raw_nm)).to_vec()
                } else {
                    raw_nm.to_vec()
                }
            };
            self.emit_token_keys(&nm_owned);
            cur = r.parent_id;
            depth += 1;
        }
    }

    pub fn clear_scratch(&mut self) {
        self.tri_scratch.clear();
        self.bi_scratch.clear();
    }

    pub fn flush_scratch(&mut self, id: u32) {
        self.tri_scratch.sort_unstable();
        self.tri_scratch.dedup();
        self.bi_scratch.sort_unstable();
        self.bi_scratch.dedup();

        let existing = id <= self.frozen_end();
        for i in 0..self.tri_scratch.len() {
            let k = self.tri_scratch[i];
            if existing {
                if varint::contains_sorted_encoded(self.snap.tri_bytes(k), id) {
                    continue;
                }
                if let Some(f) = &self.frozen
                    && let Some(l) = f.tri.get(&k)
                    && l.binary_search(&id).is_ok()
                {
                    continue;
                }
            }
            let entry = self.tri.entry(k).or_default();
            if insert_sorted(entry, id) {
                self.posting_count += 1;
                self.tri_postings += 1;
            }
        }

        for i in 0..self.bi_scratch.len() {
            let k = self.bi_scratch[i];
            if existing {
                if varint::contains_sorted_encoded(self.snap.bi_bytes(k), id) {
                    continue;
                }
                if let Some(f) = &self.frozen
                    && let Some(l) = f.bi.get(&k)
                    && l.binary_search(&id).is_ok()
                {
                    continue;
                }
            }
            let entry = self.bi.entry(k).or_default();
            if insert_sorted(entry, id) {
                self.posting_count += 1;
                self.bi_postings += 1;
            }
        }
        self.clear_scratch();
    }

    /// Appends `id` to the posting list of every key in the union of two
    /// already-sorted, deduped key arrays (`index.zig:addPostingsMerged`).
    pub fn add_postings_merged(
        &mut self,
        id: u32,
        tri_a: &[u32],
        tri_b: &[u32],
        bi_a: &[u16],
        bi_b: &[u16],
    ) {
        debug_assert!(tri_a.is_sorted() && tri_a.windows(2).all(|w| w[0] != w[1]));
        debug_assert!(tri_b.is_sorted() && tri_b.windows(2).all(|w| w[0] != w[1]));
        debug_assert!(bi_a.is_sorted() && bi_a.windows(2).all(|w| w[0] != w[1]));
        debug_assert!(bi_b.is_sorted() && bi_b.windows(2).all(|w| w[0] != w[1]));
        let mut i = 0;
        let mut j = 0;
        let mut last: Option<u32> = None;
        while i < tri_a.len() || j < tri_b.len() {
            let k = if j >= tri_b.len() || (i < tri_a.len() && tri_a[i] <= tri_b[j]) {
                let v = tri_a[i];
                i += 1;
                v
            } else {
                let v = tri_b[j];
                j += 1;
                v
            };
            if last == Some(k) {
                continue;
            }
            last = Some(k);
            let list = self.tri.entry(k).or_default();
            if list.last() == Some(&id) {
                continue;
            }
            list.push(id);
            self.posting_count += 1;
            self.tri_postings += 1;
        }
        i = 0;
        j = 0;
        let mut last_bi: Option<u16> = None;
        while i < bi_a.len() || j < bi_b.len() {
            let k = if j >= bi_b.len() || (i < bi_a.len() && bi_a[i] <= bi_b[j]) {
                let v = bi_a[i];
                i += 1;
                v
            } else {
                let v = bi_b[j];
                j += 1;
                v
            };
            if last_bi == Some(k) {
                continue;
            }
            last_bi = Some(k);
            let list = self.bi.entry(k).or_default();
            if list.last() == Some(&id) {
                continue;
            }
            list.push(id);
            self.posting_count += 1;
            self.bi_postings += 1;
        }
    }

    #[inline]
    pub fn posting_reader(&self) -> PostingReader<'_> {
        PostingReader {
            index: self,
            snapshot: self.snap.posting_view(),
        }
    }

    pub fn tri_merged_into(&self, key: u32, out: &mut Vec<u32>) {
        self.posting_reader().tri_merged_into(key, out);
    }

    pub fn bi_merged_into(&self, key: u16, out: &mut Vec<u32>) {
        self.posting_reader().bi_merged_into(key, out);
    }

    fn merge_encoded(&self, bytes: &[u8], f: &[u32], d: &[u32], out: &mut Vec<u32>) {
        out.clear();
        let Ok(mut source) = EncodedPostings::new(bytes) else {
            self.merge_three(&[], f, d, out);
            return;
        };
        if source.remaining == 0 {
            self.merge_three(&[], f, d, out);
            return;
        }
        out.reserve(source.remaining as usize + f.len() + d.len());
        if f.is_empty() && d.is_empty() {
            loop {
                match source.next_id() {
                    Ok(Some(id)) => out.push(id),
                    Ok(None) => break,
                    Err(_) => {
                        out.clear();
                        return;
                    }
                }
            }
            if !self.dead.is_empty() || self.frozen.as_ref().is_some_and(|f| !f.dead.is_empty()) {
                out.retain(|&id| !self.is_dead(id));
            }
            return;
        }
        let mut snap = match source.next_id() {
            Ok(id) => id,
            Err(_) => {
                self.merge_three(&[], f, d, out);
                return;
            }
        };
        let (mut j, mut k, mut last) = (0, 0, 0);
        loop {
            let mut best = u32::MAX;
            let mut which = 0;
            if let Some(id) = snap
                && id < best
            {
                best = id;
                which = 1;
            }
            if j < f.len() && f[j] < best {
                best = f[j];
                which = 2;
            }
            if k < d.len() && d[k] < best {
                best = d[k];
                which = 3;
            }
            match which {
                0 => break,
                1 => {
                    snap = match source.next_id() {
                        Ok(id) => id,
                        Err(_) => {
                            // A corrupt snapshot source is wholly ignored,
                            // including any prefix already merged into out.
                            out.clear();
                            self.merge_three(&[], f, d, out);
                            return;
                        }
                    };
                }
                2 => j += 1,
                _ => k += 1,
            }
            if best != last {
                last = best;
                if !self.is_dead(best) {
                    out.push(best);
                }
            }
        }
        // The legacy three-way merge does not emit u32::MAX. Validate any
        // remaining encoded tail nevertheless: corruption discards the whole
        // snapshot source, just as decode_list did before materialization.
        while source.remaining != 0 {
            if source.next_id().is_err() {
                out.clear();
                self.merge_three(&[], f, d, out);
                return;
            }
        }
    }

    fn merge_three(&self, s: &[u32], f: &[u32], d: &[u32], out: &mut Vec<u32>) {
        // Common case: one sorted, deduplicated source. Same result as the
        // 3-way merge below (ids start at 1, so `last = 0` never suppresses).
        let single = match (s.is_empty(), f.is_empty(), d.is_empty()) {
            (false, true, true) => Some(s),
            (true, false, true) => Some(f),
            (true, true, false) => Some(d),
            _ => None,
        };
        if let Some(list) = single {
            if self.dead.is_empty() && self.frozen.as_ref().is_none_or(|f| f.dead.is_empty()) {
                out.extend_from_slice(list);
            } else {
                out.extend(list.iter().copied().filter(|&id| !self.is_dead(id)));
            }
            return;
        }
        let mut i = 0usize;
        let mut j = 0usize;
        let mut k = 0usize;
        let mut last = 0u32;
        loop {
            let mut best = u32::MAX;
            let mut which = 0u8;
            if i < s.len() && s[i] < best {
                best = s[i];
                which = 1;
            }
            if j < f.len() && f[j] < best {
                best = f[j];
                which = 2;
            }
            if k < d.len() && d[k] < best {
                best = d[k];
                which = 3;
            }
            match which {
                0 => break,
                1 => i += 1,
                2 => j += 1,
                _ => k += 1,
            }
            if best == last {
                continue;
            }
            last = best;
            if !self.is_dead(best) {
                out.push(best);
            }
        }
    }

    pub fn tri_list(&self, key: u32) -> Vec<u32> {
        let mut out = Vec::new();
        self.tri_merged_into(key, &mut out);
        out
    }

    pub fn bi_list(&self, key: u16) -> Vec<u32> {
        let mut out = Vec::new();
        self.bi_merged_into(key, &mut out);
        out
    }

    pub fn all_tri_keys(&self) -> Vec<u32> {
        let mut list = self.snap.all_tri_keys();
        if let Some(f) = &self.frozen {
            list.extend(f.tri.keys().copied());
        }
        list.extend(self.tri.keys().copied());
        list.sort_unstable();
        list.dedup();
        list
    }

    pub fn all_bi_keys(&self) -> Vec<u16> {
        let mut list = self.snap.all_bi_keys();
        if let Some(f) = &self.frozen {
            list.extend(f.bi.keys().copied());
        }
        list.extend(self.bi.keys().copied());
        list.sort_unstable();
        list.dedup();
        list
    }

    // ---- paths -----------------------------------------------------------

    pub fn write_path<'a>(&self, id: u32, buf: &'a mut [u8]) -> Result<&'a [u8], PathError> {
        self.reader().write_path(id, buf)
    }

    /// The full path on the heap. Not limited to PATH_MAX: deep trees are
    /// indexed through relative opens, and a path longer than 4 KiB must not
    /// read as missing (M2-108).
    pub fn path_alloc(&self, id: u32) -> Result<Vec<u8>, PathError> {
        let mut buf = [0u8; 4096];
        if let Ok(p) = self.write_path(id, &mut buf) {
            return Ok(p.to_vec());
        }
        // write_path bounds depth at 256 components of at most 255 bytes.
        let mut big = vec![0u8; 257 * 256];
        let n = self.write_path(id, &mut big)?.len();
        big.truncate(n);
        Ok(big)
    }

    fn path_matches(&self, id: u32, p: &[u8]) -> bool {
        let mut buf = [0u8; 4096];
        let Ok(got) = self.write_path(id, &mut buf) else {
            return false;
        };
        got == p
    }

    pub fn lookup_path(&self, path: &[u8]) -> Option<u32> {
        let p = strip_slash(path);
        self.lookup_hashed(path_hash(p), p)
    }

    /// Candidate identities only: callers must validate liveness and the rebuilt path.
    /// Frozen and snapshot mappings may still refer to a renamed or deleted record.
    pub fn ids_for_hash(&self, h: u64, out: &mut Vec<u32>) {
        out.clear();
        if let Some(&id) = self.path_map.get(&h) {
            out.push(id);
        }
        if let Some(frozen) = &self.frozen
            && let Some(&id) = frozen.path_map.get(&h)
        {
            out.push(id);
        }
        out.extend(self.snap.lookup_hash(h));
        out.sort_unstable();
        out.dedup();
    }

    pub fn lookup_hashed(&self, h: u64, path: &[u8]) -> Option<u32> {
        let p = strip_slash(path);
        if let Some(&id) = self.path_map.get(&h)
            && self.get(id).is_some()
            && self.path_matches(id, p)
        {
            return Some(id);
        }
        if let Some(f) = &self.frozen
            && let Some(&id) = f.path_map.get(&h)
            && self.get(id).is_some()
            && self.path_matches(id, p)
        {
            return Some(id);
        }
        self.snap
            .lookup_hash(h)
            .into_iter()
            .find(|&id| self.get(id).is_some() && self.path_matches(id, p))
    }
}

/// Borrowed view of an [`Index`] with the snapshot sections resolved once.
/// Same results as the `Index` accessors, which delegate here.
#[derive(Clone, Copy)]
pub struct Reader<'a> {
    idx: &'a Index,
    snap_records: &'a [[u8; snapshot::RECORD_SIZE]],
    snap_names: &'a [u8],
}

impl<'a> Reader<'a> {
    #[inline(always)]
    pub fn get_raw(&self, id: u32) -> Option<Record> {
        self.idx.get_raw_with(id, |id| {
            snapshot::decode_record(self.snap_records.get(id as usize)?).ok()
        })
    }

    #[inline(always)]
    pub fn get(&self, id: u32) -> Option<Record> {
        let r = self.get_raw(id)?;
        if r.kind == Kind::Unknown || self.idx.is_dead(id) {
            return None;
        }
        Some(r)
    }

    #[inline]
    pub fn name(&self, r: &Record) -> &'a [u8] {
        let names = self.snap_names;
        self.idx.name_with(r, || names)
    }

    pub fn write_path<'b>(&self, id: u32, buf: &'b mut [u8]) -> Result<&'b [u8], PathError> {
        let mut end = buf.len();
        let mut cur = id;
        let mut first = true;
        let mut depth = 0u32;
        while cur != 0 {
            if depth > 256 {
                return Err(PathError::NoSpaceLeft);
            }
            let r = self.get_raw(cur).ok_or(PathError::NoSpaceLeft)?;
            let n = self.name(&r);
            if r.parent_id != 0 {
                if !first {
                    if end < 1 {
                        return Err(PathError::NoSpaceLeft);
                    }
                    end -= 1;
                    buf[end] = b'/';
                }
                if end < n.len() {
                    return Err(PathError::NoSpaceLeft);
                }
                end -= n.len();
                buf[end..end + n.len()].copy_from_slice(n);
            } else {
                let root = strip_slash(n);
                if !first {
                    if end < 1 {
                        return Err(PathError::NoSpaceLeft);
                    }
                    end -= 1;
                    buf[end] = b'/';
                }
                if end < root.len() {
                    return Err(PathError::NoSpaceLeft);
                }
                end -= root.len();
                buf[end..end + root.len()].copy_from_slice(root);
            }
            first = false;
            cur = r.parent_id;
            depth += 1;
        }
        let len = buf.len() - end;
        buf.copy_within(end.., 0);
        Ok(&buf[..len])
    }
}

#[inline]
pub const fn trigram_key(a: u8, b: u8, c: u8) -> u32 {
    tokenize::trigram_key(a, b, c)
}

#[inline]
pub const fn bigram_key(a: u8, b: u8) -> u16 {
    tokenize::bigram_key(a, b)
}

fn insert_sorted(l: &mut Vec<u32>, id: u32) -> bool {
    if l.last().is_none_or(|&last| last < id) {
        l.push(id);
        return true;
    }
    let pos = snapshot::lower_bound(l, &id);
    if pos < l.len() && l[pos] == id {
        return false;
    }
    l.insert(pos, id);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stats_tokens_deduplicate_folded_tokens_and_truncate_before_folding() {
        let mut idx = Index::new();
        idx.token_set = Some(HashSet::new());
        idx.track_tokens("café cafe FOO foo".as_bytes());
        assert_eq!(
            idx.token_set.as_ref().unwrap(),
            &HashSet::from([b"cafe".to_vec(), b"foo".to_vec()])
        );
        let mut long = vec![b'a'; 513];
        idx.track_tokens(&long);
        long[512] = b'b';
        idx.track_tokens(&long);
        let tokens = idx.token_set.as_ref().unwrap().clone();
        assert_eq!(tokens.len(), 3);
        assert!(tokens.contains(&vec![b'a'; 512]));
        idx.freeze();
        idx.unfreeze();
        idx.clear();
        assert_eq!(idx.token_set.as_ref().unwrap(), &tokens);
    }

    fn encoded(ids: &[u32]) -> Vec<u8> {
        let mut bytes = vec![0; varint::list_encoded_len(ids)];
        varint::encode_list(&mut bytes, ids);
        bytes
    }

    #[test]
    fn encoded_postings_merge_sorted_sources_and_tombstones() {
        let mut idx = Index::new();
        idx.dead.insert(3);
        let mut out = vec![99];
        idx.merge_encoded(
            &encoded(&[1, 3, 5, 200]),
            &[2, 3, 5],
            &[3, 4, 200],
            &mut out,
        );
        assert_eq!(out, [1, 2, 4, 5, 200]);
        idx.merge_encoded(&encoded(&[1, 3, 5, 200]), &[], &[], &mut out);
        assert_eq!(out, [1, 5, 200]);
        idx.merge_encoded(&[], &[2, 3], &[3, 4], &mut out);
        assert_eq!(out, [2, 4]);
    }

    #[test]
    fn corrupt_snapshot_posting_prefix_is_wholly_ignored() {
        let idx = Index::new();
        for bytes in [
            vec![2, 1, 0],                            // Duplicate gap after a valid prefix.
            vec![2, 1, 0x80],                         // Truncated second varint.
            vec![2, 0xff, 0xff, 0xff, 0xff, 0x0f, 1], // Accumulated id overflow.
            vec![0x80],                               // Truncated list header.
        ] {
            let mut out = vec![99];
            idx.merge_encoded(&bytes, &[2, 4], &[4, 6], &mut out);
            assert_eq!(out, [2, 4, 6], "{bytes:?}");
            idx.merge_encoded(&bytes, &[], &[], &mut out);
            assert!(out.is_empty(), "{bytes:?}");
        }
    }

    #[test]
    fn encoded_merge_retains_reference_single_source_boundary_semantics() {
        let idx = Index::new();
        let mut out = Vec::new();
        idx.merge_encoded(&encoded(&[0, 2, u32::MAX]), &[], &[], &mut out);
        assert_eq!(out, [0, 2, u32::MAX]);
        // The reference multi-source iterator uses 0 / MAX as sentinels.
        idx.merge_encoded(&encoded(&[0, 2, u32::MAX]), &[1, u32::MAX], &[], &mut out);
        assert_eq!(out, [1, 2]);
        idx.merge_encoded(&encoded(&[]), &[0, u32::MAX], &[], &mut out);
        assert_eq!(out, [0, u32::MAX]);
    }

    #[test]
    fn cached_postings_follow_mutable_layers_and_snapshot_replacement() {
        let mut idx = Index::new();
        let root = idx.add_record(0, b"/cache-fixture", Kind::Dir, 0, 0, 0);
        for _ in 0..80 {
            let id = idx.add_record(root, b"alpha", Kind::File, 0, 0, 0);
            idx.emit_keys(b"alpha", true);
            idx.flush_scratch(id);
        }
        let tri = tokenize::trigram_key(b'a', b'l', b'p');
        let bi = tokenize::bigram_key(b'a', b'l');
        let bytes = snapshot::build(&idx, 1, &[], &[], &[]);
        idx.publish_snapshot(snapshot::parse_slice(&bytes).unwrap());
        assert_eq!(idx.tri_list(tri), (2..=81).collect::<Vec<_>>());
        assert_eq!(idx.bi_list(bi), (2..=81).collect::<Vec<_>>());
        for dead in [2, 3] {
            let id = idx.add_record(root, b"alpha", Kind::File, 0, 0, 0);
            idx.emit_keys(b"alpha", true);
            idx.flush_scratch(id);
            idx.tombstone(dead);
            if dead == 2 {
                idx.freeze();
            }
        }
        assert_eq!(idx.tri_list(tri), (4..=83).collect::<Vec<_>>());
        assert_eq!(idx.bi_list(bi), (4..=83).collect::<Vec<_>>());
        idx.unfreeze();
        let bytes = snapshot::build(&idx, 1, &[], &[], &[]);
        idx.publish_snapshot(snapshot::parse_slice(&bytes).unwrap());
        assert_eq!(idx.tri_list(tri), (4..=83).collect::<Vec<_>>());
        idx.clear();
        assert!(idx.tri_list(tri).is_empty());
        assert!(idx.bi_list(bi).is_empty());
    }

    #[test]
    fn posting_cache_bounds_eviction_and_corruption_preserve_ids() {
        let mut cache = PostingCache::default();
        let ids = [0, 2, u32::MAX];
        let bytes = encoded(&ids);
        for key in 0..=POSTING_CACHE_KEYS as u64 {
            assert_eq!(cache.get_or_decode(key, &bytes), Some(ids.as_slice()));
        }
        assert_eq!(cache.lists.len(), POSTING_CACHE_KEYS);
        assert_eq!(cache.get_or_decode(0, &bytes), Some(ids.as_slice()));
        let large: Vec<_> = (0..POSTING_CACHE_IDS as u32).collect();
        assert_eq!(
            cache.get_or_decode(u64::MAX, &encoded(&large)),
            Some(large.as_slice())
        );
        assert_eq!(cache.ids, POSTING_CACHE_IDS);
        assert_eq!(cache.get_or_decode(1, &bytes), Some(ids.as_slice()));
        assert_eq!(cache.ids, ids.len());
        assert!(cache.get_or_decode(2, &[2, 1, 0]).is_none());
        assert_eq!(cache.get_or_decode(2, &bytes), Some(ids.as_slice()));
    }

    #[test]
    fn frozen_reader_survives_clear() {
        let mut idx = Index::new();
        let root = idx.add_record(0, b"/root", Kind::Dir, 0, 0, 0);
        idx.freeze();
        let reader = Arc::clone(idx.frozen.as_ref().unwrap());
        idx.clear();
        assert_eq!(idx.count(), 0);
        assert_eq!(reader.name_of(root), b"/root");
    }

    #[test]
    fn frozen_reader_drops_before_rollback() {
        let mut idx = Index::new();
        let root = idx.add_record(0, b"/root", Kind::Dir, 0, 0, 0);
        idx.freeze();
        let reader = Arc::clone(idx.frozen.as_ref().unwrap());
        let file = idx.add_record(root, b"fresh", Kind::File, 0, 1, 2);
        assert!(reader.get(file).is_none());
        drop(reader);
        idx.unfreeze();
        assert!(idx.frozen.is_none());
        assert_eq!(idx.lookup_path(b"/root/fresh"), Some(file));
        assert_eq!(idx.name_of(root), b"/root");
    }

    #[test]
    fn index_records_and_paths() {
        let mut idx = Index::new();
        let root = idx.add_record(0, b"/tmp/root", Kind::Dir, 0, 0, 0);
        let src = idx.add_record(root, b"src", Kind::Dir, 0, 0, 0);
        let f = idx.add_record(src, b"bar.rs", Kind::File, 0, 10, 5);
        let mut buf = [0u8; 256];
        assert_eq!(
            b"/tmp/root/src/bar.rs",
            idx.write_path(f, &mut buf).unwrap()
        );
        assert_eq!(b"/tmp/root", idx.write_path(root, &mut buf).unwrap());
        assert_eq!(Some(f), idx.lookup_path(b"/tmp/root/src/bar.rs"));
        assert_eq!(None, idx.lookup_path(b"/tmp/root/src/nope"));
        assert_eq!(Some(root), idx.lookup_path(b"/tmp/root/"));
        assert_eq!(
            child_path_hash(b"/tmp/root/src", b"bar.rs"),
            path_hash(b"/tmp/root/src/bar.rs")
        );
        idx.tombstone(src);
        assert_eq!(None, idx.lookup_path(b"/tmp/root/src/bar.rs"));
        assert!(idx.get(f).is_none());
        assert!(idx.get(root).is_some());
    }

    #[test]
    fn deferred_recents_reject_interleaved_mutations_and_clear() {
        let mut idx = Index::new();
        let root = idx.add_record(0, b"/fixture", Kind::Dir, 0, 0, 0);
        let id = idx.add_record(root, b"one", Kind::File, 0, 0, 10);
        for mutation in 0..3 {
            let revision = idx.recents_revision();
            let mut stale = Index::new();
            stale.push_recent(id, 10);
            match mutation {
                0 => idx.push_recent(id, 20),
                1 => idx.remove_recent(id),
                _ => idx.clear(),
            }
            let current: Vec<_> = idx
                .recent_list()
                .iter()
                .map(|r| (r.id, r.mtime_ns))
                .collect();
            assert_ne!(idx.recents_revision(), revision);
            assert!(!idx.install_recents_if_unchanged(revision, &mut stale));
            assert_eq!(
                idx.recent_list()
                    .iter()
                    .map(|r| (r.id, r.mtime_ns))
                    .collect::<Vec<_>>(),
                current
            );
        }
        let revision = idx.recents_revision();
        let mut rebuilt = Index::new();
        assert!(idx.install_recents_if_unchanged(revision, &mut rebuilt));
        assert!(!idx.recents_dirty);
        assert_ne!(idx.recents_revision(), revision);
    }

    #[test]
    fn recents_heap_keeps_top_by_mtime() {
        let mut idx = Index::new();
        let root = idx.add_record(0, b"/r", Kind::Dir, 0, 0, 0);
        for i in 0..100i64 {
            idx.add_record(root, b"f", Kind::File, 0, 0, (i * 7919).rem_euclid(101));
        }
        let s = idx.recent_list();
        assert_eq!(RECENTS_CAP, s.len());
        for w in s.windows(2) {
            assert!(w[0].mtime_ns >= w[1].mtime_ns);
        }
        assert_eq!(100, s[0].mtime_ns);
    }

    #[test]
    fn recent_refill_after_deleting_overflow_burst_keeps_newest_survivors() {
        let mut index = Index::new();
        let root = index.add_record(0, b"/root", Kind::Dir, 0, 0, 0);
        let survivors: Vec<_> = (0..40)
            .map(|n| {
                index.add_record(
                    root,
                    format!("survivor{n}").as_bytes(),
                    Kind::File,
                    0,
                    0,
                    1000 + n,
                )
            })
            .collect();
        let burst: Vec<_> = (0..100)
            .map(|n| {
                index.add_record(
                    root,
                    format!("newest{n}").as_bytes(),
                    Kind::File,
                    0,
                    0,
                    1_000_000 + n,
                )
            })
            .collect();
        for id in burst {
            index.tombstone(id);
        }
        index.refresh_recents();
        let actual: Vec<_> = index.recent_list().iter().map(|entry| entry.id).collect();
        let expected: Vec<_> = survivors.into_iter().rev().take(RECENTS_CAP).collect();
        assert_eq!(actual, expected);
    }

    #[test]
    fn perf_recents_stay_exact_under_random_churn_without_rescanning_on_each_deletion() {
        let mut idx = Index::new();
        let root = idx.add_record(0, b"/r", Kind::Dir, 0, 0, 0);
        let mut live: Vec<u32> = Vec::new();
        let mut rescans = 0usize;
        let mut rng = 0x5eedu64;
        let mut next_u64 = || {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
            rng
        };

        for _ in 0..6000 {
            let roll = (next_u64() % 10) as u8;
            if roll < 5 || live.len() < 40 {
                let m = (next_u64() % 5001) as i64;
                let id = idx.add_record(root, b"f", Kind::File, 0, 0, m);
                live.push(id);
            } else if roll < 7 {
                let at = (next_u64() as usize) % live.len();
                let id = live[at];
                let m = (next_u64() % 5001) as i64;
                if let Some(r) = idx.get_mut(id) {
                    r.mtime_ns = m;
                }
                idx.push_recent(id, m);
            } else {
                let at = (next_u64() as usize) % live.len();
                let id = live.swap_remove(at);
                idx.tombstone(id);
            }
            if idx.recents_dirty {
                rescans += 1;
            }
            idx.refresh_recents();
            let mut mtimes: Vec<i64> = live
                .iter()
                .map(|&id| idx.get(id).unwrap().mtime_ns)
                .collect();
            mtimes.sort_unstable_by(|a, b| b.cmp(a));
            let shown = idx.recent_list();
            assert_eq!(RECENTS_CAP.min(mtimes.len()), shown.len());
            for (r, &m) in shown.iter().zip(&mtimes) {
                assert_eq!(m, r.mtime_ns);
            }
        }
        assert!(rescans < 600);
    }

    #[test]
    fn postings_sorted_and_deduped() {
        let mut idx = Index::new();
        let root = idx.add_record(0, b"/r", Kind::Dir, 0, 0, 0);
        let a = idx.add_record(root, b"aaa_aaa", Kind::File, 0, 0, 0);
        idx.emit_keys(b"aaa_aaa", true);
        idx.emit_token_keys(b"aaa_aaa");
        idx.flush_scratch(a);
        let b = idx.add_record(root, b"aaab", Kind::File, 0, 0, 0);
        idx.emit_keys(b"aaab", true);
        idx.flush_scratch(b);
        let l = idx.tri_list(trigram_key(b'a', b'a', b'a'));
        assert_eq!(&[a, b], l.as_slice());
        idx.tombstone(a);
        assert_eq!(&[b], idx.tri_list(trigram_key(b'a', b'a', b'a')).as_slice());
    }

    #[test]
    fn add_postings_merged_matches_flush_scratch_on_random_sorted_keys() {
        let mut rng = 0x5eed_f1d1_u64;
        let mut next = || {
            rng = rng.wrapping_mul(0x9e37_79b9_7f4a_7c15).wrapping_add(1);
            rng
        };
        for n in 0..40 {
            let tri_a = sorted_unique_u32(&mut next, 8);
            let tri_b = sorted_unique_u32(&mut next, 8);
            let bi_a = sorted_unique_u16(&mut next, 6);
            let bi_b = sorted_unique_u16(&mut next, 6);
            let id = 10 + n;
            let mut old = Index::new();
            old.tri_scratch.extend_from_slice(&tri_a);
            old.tri_scratch.extend_from_slice(&tri_b);
            old.bi_scratch.extend_from_slice(&bi_a);
            old.bi_scratch.extend_from_slice(&bi_b);
            old.flush_scratch(id);
            let mut merged = Index::new();
            merged.add_postings_merged(id, &tri_a, &tri_b, &bi_a, &bi_b);
            assert_eq!(old.tri_postings, merged.tri_postings);
            assert_eq!(old.bi_postings, merged.bi_postings);
            assert_eq!(old.posting_count, merged.posting_count);
            for k in tri_a.iter().chain(tri_b.iter()) {
                assert_eq!(
                    old.tri.get(k).map(Vec::as_slice),
                    merged.tri.get(k).map(Vec::as_slice)
                );
            }
            for k in bi_a.iter().chain(bi_b.iter()) {
                assert_eq!(
                    old.bi.get(k).map(Vec::as_slice),
                    merged.bi.get(k).map(Vec::as_slice)
                );
            }
        }
    }

    fn sorted_unique_u32(next: &mut impl FnMut() -> u64, n: usize) -> Vec<u32> {
        let mut v: Vec<u32> = (0..n).map(|_| (next() % 50) as u32).collect();
        v.sort_unstable();
        v.dedup();
        v
    }

    fn sorted_unique_u16(next: &mut impl FnMut() -> u64, n: usize) -> Vec<u16> {
        let mut v: Vec<u16> = (0..n).map(|_| (next() % 40) as u16).collect();
        v.sort_unstable();
        v.dedup();
        v
    }
}
