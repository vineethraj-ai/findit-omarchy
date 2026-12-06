//! Snapshot format v5 (`snapshot.fndt`), parser, view, and serializer (`engine/src/snapshot.zig`).
//!
//! Layout: a 4096-byte little-endian `Header` followed by 8-byte aligned sections.
//! `checksum = xxh64(bytes[4096..], 0)`.
//! `findit-core` is `#![forbid(unsafe_code)]` and sees mapped or heap bytes through
//! the `SnapshotBytes` trait (`AsRef<[u8]> + Send + Sync + 'static`).

use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use xxhash_rust::xxh64::{Xxh64, xxh64};

use crate::index::{Index, Kind, RECENTS_KEEP, RecentEntry, Record, path_hash};
use crate::varint;

pub const MAGIC: [u8; 4] = *b"FNDT";
pub const VERSION: u32 = 5;
pub const HEADER_SIZE: usize = 4096;
pub const RECORD_SIZE: usize = 40;
pub const RECENT_ENTRY_SIZE: usize = 16;
pub const STREAM_BUFFER: usize = 16 << 20;

pub const FILE_NAME: &str = "snapshot.fndt";
/// The pre-2.0 fixed temporary name. Writers now use [`unique_tmp_name`]; the
/// writer loader still removes this name left by older versions.
pub const TMP_NAME: &str = "snapshot.fndt.tmp";
pub const BAK_NAME: &str = "snapshot.fndt.bak";

/// Backing byte buffer for an immutable snapshot (either an `Mmap` from `findit-sys`
/// or a `Vec<u8>` in memory).
pub trait SnapshotBytes: AsRef<[u8]> + Send + Sync + 'static {}

impl SnapshotBytes for Vec<u8> {}
impl SnapshotBytes for Box<[u8]> {}
impl SnapshotBytes for &'static [u8] {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Section {
    pub off: u64,
    pub len: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub enum SectionId {
    Names = 0,
    Records = 1,
    Roots = 2,
    TriKeys = 3,
    TriOffs = 4,
    TriIds = 5,
    BiKeys = 6,
    BiOffs = 7,
    BiIds = 8,
    PathHash = 9,
    PathIds = 10,
    Recents = 11,
    FsEvents = 12,
    Repos = 13,
    Tags = 14,
}

pub const SECTION_COUNT: usize = 15;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    pub magic: [u8; 4],
    pub version: u32,
    pub snapshot_gen: u64,
    pub payload_len: u64,
    pub checksum: u64,
    pub created_ms: u64,
    pub record_count: u32,
    pub root_count: u32,
    pub file_count: u32,
    pub dir_count: u32,
    pub package_count: u32,
    pub symlink_count: u32,
    pub dead_count: u32,
    pub reserved0: u32,
    pub tri_postings: u64,
    pub bi_postings: u64,
    pub sections: [Section; SECTION_COUNT],
}

impl Default for Header {
    fn default() -> Self {
        Self {
            magic: MAGIC,
            version: VERSION,
            snapshot_gen: 0,
            payload_len: 0,
            checksum: 0,
            created_ms: 0,
            record_count: 0,
            root_count: 0,
            file_count: 0,
            dir_count: 0,
            package_count: 0,
            symlink_count: 0,
            dead_count: 0,
            reserved0: 0,
            tri_postings: 0,
            bi_postings: 0,
            sections: [Section::default(); SECTION_COUNT],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotError {
    CorruptSnapshot,
    NewerVersion,
    NotFound,
    Io,
}

impl From<io::Error> for SnapshotError {
    fn from(e: io::Error) -> Self {
        if e.kind() == io::ErrorKind::NotFound {
            SnapshotError::NotFound
        } else {
            SnapshotError::Io
        }
    }
}

#[inline]
fn read_u16_le(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

#[inline]
fn read_u32_le(b: &[u8], off: usize) -> u32 {
    // One range check instead of four element checks (hot in key searches).
    u32::from_le_bytes(b[off..off + 4].try_into().expect("4 bytes"))
}

#[inline]
fn read_u64_le(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(b[off..off + 8].try_into().expect("8 bytes"))
}

#[inline]
fn read_i64_le(b: &[u8], off: usize) -> i64 {
    i64::from_le_bytes([
        b[off],
        b[off + 1],
        b[off + 2],
        b[off + 3],
        b[off + 4],
        b[off + 5],
        b[off + 6],
        b[off + 7],
    ])
}

impl Header {
    pub fn decode(buf: &[u8]) -> Result<Self, SnapshotError> {
        if buf.len() < 8 {
            return Err(SnapshotError::CorruptSnapshot);
        }
        let magic = [buf[0], buf[1], buf[2], buf[3]];
        let version = read_u32_le(buf, 4);
        if magic == MAGIC && version > VERSION {
            return Err(SnapshotError::NewerVersion);
        }
        if buf.len() < HEADER_SIZE || magic != MAGIC || version != VERSION {
            return Err(SnapshotError::CorruptSnapshot);
        }
        let mut sections = [Section::default(); SECTION_COUNT];
        for (i, sec) in sections.iter_mut().enumerate() {
            let base = 88 + i * 16;
            sec.off = read_u64_le(buf, base);
            sec.len = read_u64_le(buf, base + 8);
        }
        Ok(Self {
            magic,
            version,
            snapshot_gen: read_u64_le(buf, 8),
            payload_len: read_u64_le(buf, 16),
            checksum: read_u64_le(buf, 24),
            created_ms: read_u64_le(buf, 32),
            record_count: read_u32_le(buf, 40),
            root_count: read_u32_le(buf, 44),
            file_count: read_u32_le(buf, 48),
            dir_count: read_u32_le(buf, 52),
            package_count: read_u32_le(buf, 56),
            symlink_count: read_u32_le(buf, 60),
            dead_count: read_u32_le(buf, 64),
            reserved0: read_u32_le(buf, 68),
            tri_postings: read_u64_le(buf, 72),
            bi_postings: read_u64_le(buf, 80),
            sections,
        })
    }

    pub fn encode(&self, out: &mut [u8; HEADER_SIZE]) {
        out.fill(0);
        out[0..4].copy_from_slice(&self.magic);
        out[4..8].copy_from_slice(&self.version.to_le_bytes());
        out[8..16].copy_from_slice(&self.snapshot_gen.to_le_bytes());
        out[16..24].copy_from_slice(&self.payload_len.to_le_bytes());
        out[24..32].copy_from_slice(&self.checksum.to_le_bytes());
        out[32..40].copy_from_slice(&self.created_ms.to_le_bytes());
        out[40..44].copy_from_slice(&self.record_count.to_le_bytes());
        out[44..48].copy_from_slice(&self.root_count.to_le_bytes());
        out[48..52].copy_from_slice(&self.file_count.to_le_bytes());
        out[52..56].copy_from_slice(&self.dir_count.to_le_bytes());
        out[56..60].copy_from_slice(&self.package_count.to_le_bytes());
        out[60..64].copy_from_slice(&self.symlink_count.to_le_bytes());
        out[64..68].copy_from_slice(&self.dead_count.to_le_bytes());
        out[68..72].copy_from_slice(&self.reserved0.to_le_bytes());
        out[72..80].copy_from_slice(&self.tri_postings.to_le_bytes());
        out[80..88].copy_from_slice(&self.bi_postings.to_le_bytes());
        for (i, sec) in self.sections.iter().enumerate() {
            let base = 88 + i * 16;
            out[base..base + 8].copy_from_slice(&sec.off.to_le_bytes());
            out[base + 8..base + 16].copy_from_slice(&sec.len.to_le_bytes());
        }
    }
}

#[inline]
pub fn decode_record(bytes: &[u8]) -> Result<Record, SnapshotError> {
    if bytes.len() < RECORD_SIZE {
        return Err(SnapshotError::CorruptSnapshot);
    }
    let kind = Kind::from_u8(bytes[10]).ok_or(SnapshotError::CorruptSnapshot)?;
    Ok(Record {
        parent_id: read_u32_le(bytes, 0),
        name_off: read_u32_le(bytes, 4),
        name_len: read_u16_le(bytes, 8),
        kind,
        flags: bytes[11],
        repo_id: read_u32_le(bytes, 12),
        size: read_u64_le(bytes, 16),
        mtime_ns: read_i64_le(bytes, 24),
        inode: read_u64_le(bytes, 32),
    })
}

#[inline]
pub fn encode_record(r: &Record, out: &mut [u8; RECORD_SIZE]) {
    out[0..4].copy_from_slice(&r.parent_id.to_le_bytes());
    out[4..8].copy_from_slice(&r.name_off.to_le_bytes());
    out[8..10].copy_from_slice(&r.name_len.to_le_bytes());
    out[10] = r.kind as u8;
    out[11] = r.flags;
    out[12..16].copy_from_slice(&r.repo_id.to_le_bytes());
    out[16..24].copy_from_slice(&r.size.to_le_bytes());
    out[24..32].copy_from_slice(&r.mtime_ns.to_le_bytes());
    out[32..40].copy_from_slice(&r.inode.to_le_bytes());
}

#[inline]
pub fn decode_recent_entry(bytes: &[u8]) -> RecentEntry {
    RecentEntry {
        id: read_u32_le(bytes, 0),
        mtime_ns: read_i64_le(bytes, 8),
    }
}

#[inline]
pub fn encode_recent_entry(e: &RecentEntry, out: &mut [u8; RECENT_ENTRY_SIZE]) {
    out[0..4].copy_from_slice(&e.id.to_le_bytes());
    out[4..8].copy_from_slice(&0u32.to_le_bytes());
    out[8..16].copy_from_slice(&e.mtime_ns.to_le_bytes());
}

/// Validated zero-copy view over a `SnapshotBytes` backing buffer.
#[derive(Clone, Default)]
pub struct View {
    backing: Option<Arc<dyn SnapshotBytes>>,
    pub(crate) postings: Arc<std::sync::Mutex<crate::index::PostingCache>>,
    pub r#gen: u64,
    pub bytes: usize,
    pub record_count: u32,
    pub root_count: u32,
    pub file_count: u32,
    pub dir_count: u32,
    pub package_count: u32,
    pub symlink_count: u32,
    pub dead_count: u32,
    pub tri_postings: u64,
    pub bi_postings: u64,
    sections: [Section; SECTION_COUNT],
}

impl std::fmt::Debug for View {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("View")
            .field("gen", &self.r#gen)
            .field("bytes", &self.bytes)
            .field("record_count", &self.record_count)
            .finish()
    }
}

/// Borrowed posting sections; resolve backing storage and section ranges once per batch.
pub(crate) struct PostingView<'a> {
    tri_keys: &'a [[u8; 4]],
    tri_offs: &'a [[u8; 4]],
    tri_ids: &'a [u8],
    bi_keys: &'a [[u8; 2]],
    bi_offs: &'a [[u8; 4]],
    bi_ids: &'a [u8],
}

impl<'a> PostingView<'a> {
    pub(crate) fn tri_bytes(&self, key: u32) -> &'a [u8] {
        let keys = self.tri_keys;
        let n = keys.len();
        let mut lo = 0usize;
        let mut remaining = keys;
        while !remaining.is_empty() {
            let mid = remaining.len() / 2;
            let k = u32::from_le_bytes(remaining[mid]);
            if k < key {
                lo += mid + 1;
                remaining = &remaining[mid + 1..];
            } else {
                remaining = &remaining[..mid];
            }
        }
        if lo >= n || u32::from_le_bytes(keys[lo]) != key {
            return &[];
        }
        let offs = self.tri_offs;
        let start = u32::from_le_bytes(offs[lo]) as usize;
        let end = u32::from_le_bytes(offs[lo + 1]) as usize;
        &self.tri_ids[start..end]
    }

    pub(crate) fn bi_bytes(&self, key: u16) -> &'a [u8] {
        let keys = self.bi_keys;
        let n = keys.len();
        let mut lo = 0usize;
        let mut remaining = keys;
        while !remaining.is_empty() {
            let mid = remaining.len() / 2;
            let k = u16::from_le_bytes(remaining[mid]);
            if k < key {
                lo += mid + 1;
                remaining = &remaining[mid + 1..];
            } else {
                remaining = &remaining[..mid];
            }
        }
        if lo >= n || u16::from_le_bytes(keys[lo]) != key {
            return &[];
        }
        let offs = self.bi_offs;
        let start = u32::from_le_bytes(offs[lo]) as usize;
        let end = u32::from_le_bytes(offs[lo + 1]) as usize;
        &self.bi_ids[start..end]
    }
}

impl View {
    pub fn empty() -> Self {
        Self::default()
    }

    #[inline]
    pub fn count(&self) -> u32 {
        self.record_count.saturating_sub(1)
    }

    #[inline]
    pub fn raw_bytes(&self) -> &[u8] {
        match &self.backing {
            Some(b) => (**b).as_ref(),
            None => &[],
        }
    }

    /// Records (bounded by `record_count`) and names, resolved from the
    /// backing once. Hot loops hold these instead of re-resolving the
    /// backing for every record (`snapshot.zig` reads records in place).
    #[inline]
    pub(crate) fn record_sections(&self) -> (&[[u8; RECORD_SIZE]], &[u8]) {
        let records = self
            .section_bytes(SectionId::Records)
            .as_chunks::<RECORD_SIZE>()
            .0;
        let records = &records[..records.len().min(self.record_count as usize)];
        (records, self.section_bytes(SectionId::Names))
    }

    #[inline]
    pub(crate) fn posting_view(&self) -> PostingView<'_> {
        let bytes = self.raw_bytes();
        let section = |id: SectionId| {
            let sec = self.sections[id as usize];
            if sec.len == 0 {
                &[][..]
            } else {
                let start = sec.off as usize;
                &bytes[start..start + sec.len as usize]
            }
        };
        PostingView {
            tri_keys: section(SectionId::TriKeys).as_chunks::<4>().0,
            tri_offs: section(SectionId::TriOffs).as_chunks::<4>().0,
            tri_ids: section(SectionId::TriIds),
            bi_keys: section(SectionId::BiKeys).as_chunks::<2>().0,
            bi_offs: section(SectionId::BiOffs).as_chunks::<4>().0,
            bi_ids: section(SectionId::BiIds),
        }
    }

    #[inline]
    fn section_bytes(&self, id: SectionId) -> &[u8] {
        let Some(b) = &self.backing else {
            return &[];
        };
        let sec = self.sections[id as usize];
        if sec.len == 0 {
            return &[];
        }
        let start = sec.off as usize;
        let end = start + (sec.len as usize);
        &(**b).as_ref()[start..end]
    }

    #[inline]
    pub fn names(&self) -> &[u8] {
        self.section_bytes(SectionId::Names)
    }

    #[inline]
    pub fn fsevents(&self) -> &[u8] {
        self.section_bytes(SectionId::FsEvents)
    }

    #[inline]
    pub fn repos(&self) -> &[u8] {
        self.section_bytes(SectionId::Repos)
    }

    #[inline]
    pub fn tags(&self) -> &[u8] {
        self.section_bytes(SectionId::Tags)
    }

    #[inline]
    pub fn tri_ids(&self) -> &[u8] {
        self.section_bytes(SectionId::TriIds)
    }

    #[inline]
    pub fn bi_ids(&self) -> &[u8] {
        self.section_bytes(SectionId::BiIds)
    }

    #[inline]
    pub fn record(&self, id: u32) -> Option<Record> {
        if id >= self.record_count {
            return None;
        }
        let bytes = self.section_bytes(SectionId::Records);
        let off = (id as usize) * RECORD_SIZE;
        if off + RECORD_SIZE > bytes.len() {
            return None;
        }
        decode_record(&bytes[off..off + RECORD_SIZE]).ok()
    }

    /// Root discovery follows the record order, not the serialized roots
    /// section (engine.zig:rootsFromSnapshot). Decode only possible roots;
    /// copying every record adds avoidable post-map CLI startup work.
    pub fn root_records(&self) -> impl Iterator<Item = Record> + '_ {
        self.section_bytes(SectionId::Records)
            .as_chunks::<RECORD_SIZE>()
            .0
            .iter()
            .skip(1)
            .filter_map(|bytes| {
                if read_u32_le(bytes, 0) != 0 {
                    return None;
                }
                decode_record(bytes)
                    .ok()
                    .filter(|record| record.kind != Kind::Unknown)
            })
    }

    pub fn roots(&self) -> Vec<u32> {
        let b = self.section_bytes(SectionId::Roots);
        b.as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_le_bytes(*c))
            .collect()
    }

    pub fn recents(&self) -> Vec<RecentEntry> {
        let b = self.section_bytes(SectionId::Recents);
        b.as_chunks::<RECENT_ENTRY_SIZE>()
            .0
            .iter()
            .map(|c| decode_recent_entry(c))
            .collect()
    }

    #[inline]
    pub fn tri_key_count(&self) -> usize {
        self.section_bytes(SectionId::TriKeys).len() / 4
    }

    #[inline]
    pub fn tri_key_at(&self, i: usize) -> u32 {
        let b = self.section_bytes(SectionId::TriKeys);
        read_u32_le(b, i * 4)
    }

    pub fn all_tri_keys(&self) -> Vec<u32> {
        let b = self.section_bytes(SectionId::TriKeys);
        b.as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_le_bytes(*c))
            .collect()
    }

    #[inline]
    pub fn bi_key_count(&self) -> usize {
        self.section_bytes(SectionId::BiKeys).len() / 2
    }

    #[inline]
    pub fn bi_key_at(&self, i: usize) -> u16 {
        let b = self.section_bytes(SectionId::BiKeys);
        read_u16_le(b, i * 2)
    }

    pub fn all_bi_keys(&self) -> Vec<u16> {
        let b = self.section_bytes(SectionId::BiKeys);
        b.as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect()
    }

    pub fn tri_bytes(&self, key: u32) -> &[u8] {
        self.posting_view().tri_bytes(key)
    }

    pub fn tri_count(&self, key: u32) -> u32 {
        let bytes = self.tri_bytes(key);
        if bytes.is_empty() {
            return 0;
        }
        varint::list_count(bytes).unwrap_or(0)
    }

    pub fn tri_list_into<'a>(&self, key: u32, out: &'a mut [u32]) -> &'a [u32] {
        let bytes = self.tri_bytes(key);
        if bytes.is_empty() {
            return &out[..0];
        }
        let n = varint::decode_list(bytes, out).map_or(0, |s| s.len());
        &out[..n]
    }

    pub fn bi_bytes(&self, key: u16) -> &[u8] {
        self.posting_view().bi_bytes(key)
    }

    pub fn bi_count(&self, key: u16) -> u32 {
        let bytes = self.bi_bytes(key);
        if bytes.is_empty() {
            return 0;
        }
        varint::list_count(bytes).unwrap_or(0)
    }

    pub fn bi_list_into<'a>(&self, key: u16, out: &'a mut [u32]) -> &'a [u32] {
        let bytes = self.bi_bytes(key);
        if bytes.is_empty() {
            return &out[..0];
        }
        let n = varint::decode_list(bytes, out).map_or(0, |s| s.len());
        &out[..n]
    }

    pub fn lookup_hash(&self, h: u64) -> Vec<u32> {
        let ph_b = self.section_bytes(SectionId::PathHash);
        let pid_b = self.section_bytes(SectionId::PathIds);
        let n = ph_b.len() / 8;
        if n == 0 {
            return Vec::new();
        }
        let mut lo = 0usize;
        let mut hi = n;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let k = read_u64_le(ph_b, mid * 8);
            if k < h {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        let mut out = Vec::new();
        let mut i = lo;
        while i < n && read_u64_le(ph_b, i * 8) == h {
            out.push(read_u32_le(pid_b, i * 4));
            i += 1;
        }
        out
    }
}

pub fn lower_bound<T: Ord>(items: &[T], key: &T) -> usize {
    let mut lo = 0usize;
    let mut hi = items.len();
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if &items[mid] < key {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}

fn validate_section(
    buf: &[u8],
    h: &Header,
    id: SectionId,
    elem_size: usize,
) -> Result<(usize, usize), SnapshotError> {
    let s = h.sections[id as usize];
    if s.len == 0 {
        return Ok((0, 0));
    }
    if s.off < HEADER_SIZE as u64
        || !s.off.is_multiple_of(8)
        || s.off > buf.len() as u64
        || s.len > (buf.len() as u64) - s.off
    {
        return Err(SnapshotError::CorruptSnapshot);
    }
    let len = s.len as usize;
    if !len.is_multiple_of(elem_size) {
        return Err(SnapshotError::CorruptSnapshot);
    }
    Ok((s.off as usize, len / elem_size))
}

/// Parses and structurally validates a snapshot buffer (`engine/src/snapshot.zig:parse`).
/// If `verify_checksum` is true, also checks `xxh64(buf[4096..], 0) == h.checksum`.
pub fn parse_bytes(
    backing: Arc<dyn SnapshotBytes>,
    verify_checksum: bool,
) -> Result<View, SnapshotError> {
    let buf = (*backing).as_ref();
    let h = Header::decode(buf)?;
    if h.payload_len != (buf.len() - HEADER_SIZE) as u64 {
        return Err(SnapshotError::CorruptSnapshot);
    }
    if verify_checksum {
        let calc = xxh64(&buf[HEADER_SIZE..], 0);
        if calc != h.checksum {
            return Err(SnapshotError::CorruptSnapshot);
        }
    }

    let (_, names_len) = validate_section(buf, &h, SectionId::Names, 1)?;
    let (rec_off, rec_len) = validate_section(buf, &h, SectionId::Records, RECORD_SIZE)?;
    let _ = validate_section(buf, &h, SectionId::Roots, 4)?;
    let (_, tri_keys_len) = validate_section(buf, &h, SectionId::TriKeys, 4)?;
    let (tri_offs_off, tri_offs_len) = validate_section(buf, &h, SectionId::TriOffs, 4)?;
    let (_, tri_ids_len) = validate_section(buf, &h, SectionId::TriIds, 1)?;
    let (_, bi_keys_len) = validate_section(buf, &h, SectionId::BiKeys, 2)?;
    let (bi_offs_off, bi_offs_len) = validate_section(buf, &h, SectionId::BiOffs, 4)?;
    let (_, bi_ids_len) = validate_section(buf, &h, SectionId::BiIds, 1)?;
    let (_, path_hash_len) = validate_section(buf, &h, SectionId::PathHash, 8)?;
    let (_, path_ids_len) = validate_section(buf, &h, SectionId::PathIds, 4)?;
    let _ = validate_section(buf, &h, SectionId::Recents, RECENT_ENTRY_SIZE)?;
    let _ = validate_section(buf, &h, SectionId::FsEvents, 1)?;
    let _ = validate_section(buf, &h, SectionId::Repos, 1)?;
    let _ = validate_section(buf, &h, SectionId::Tags, 1)?;

    if rec_len != h.record_count as usize {
        return Err(SnapshotError::CorruptSnapshot);
    }
    let want_tri_offs = tri_keys_len + usize::from(tri_keys_len > 0);
    if tri_offs_len != want_tri_offs {
        return Err(SnapshotError::CorruptSnapshot);
    }
    let want_bi_offs = bi_keys_len + usize::from(bi_keys_len > 0);
    if bi_offs_len != want_bi_offs {
        return Err(SnapshotError::CorruptSnapshot);
    }
    if tri_offs_len > 0 {
        let last = read_u32_le(buf, tri_offs_off + (tri_offs_len - 1) * 4) as usize;
        if last != tri_ids_len {
            return Err(SnapshotError::CorruptSnapshot);
        }
    }
    if bi_offs_len > 0 {
        let last = read_u32_le(buf, bi_offs_off + (bi_offs_len - 1) * 4) as usize;
        if last != bi_ids_len {
            return Err(SnapshotError::CorruptSnapshot);
        }
    }

    let mut tri_prev = 0u32;
    for i in 0..tri_offs_len {
        let o = read_u32_le(buf, tri_offs_off + i * 4);
        if o < tri_prev || (o as usize) > tri_ids_len {
            return Err(SnapshotError::CorruptSnapshot);
        }
        tri_prev = o;
    }

    let mut bi_prev = 0u32;
    for i in 0..bi_offs_len {
        let o = read_u32_le(buf, bi_offs_off + i * 4);
        if o < bi_prev || (o as usize) > bi_ids_len {
            return Err(SnapshotError::CorruptSnapshot);
        }
        bi_prev = o;
    }

    if path_hash_len != path_ids_len {
        return Err(SnapshotError::CorruptSnapshot);
    }

    for i in 0..rec_len {
        let r = decode_record(&buf[rec_off + i * RECORD_SIZE..rec_off + (i + 1) * RECORD_SIZE])?;
        if (r.parent_id as usize) >= rec_len {
            return Err(SnapshotError::CorruptSnapshot);
        }
        if (r.name_off as usize) + (r.name_len as usize) > names_len {
            return Err(SnapshotError::CorruptSnapshot);
        }
    }
    let buf_len = buf.len();
    Ok(View {
        backing: Some(backing),
        postings: Arc::default(),
        r#gen: h.snapshot_gen,
        bytes: buf_len,
        record_count: h.record_count,
        root_count: h.root_count,
        file_count: h.file_count,
        dir_count: h.dir_count,
        package_count: h.package_count,
        symlink_count: h.symlink_count,
        dead_count: h.dead_count,
        tri_postings: h.tri_postings,
        bi_postings: h.bi_postings,
        sections: h.sections,
    })
}

pub fn parse_slice(bytes: &[u8]) -> Result<View, SnapshotError> {
    parse_bytes(Arc::new(bytes.to_vec()), false)
}

/// Verifies an open snapshot, retaining the established loader error policy.
pub fn verify_file_stream(file: &File) -> Result<Header, SnapshotError> {
    verify_stream_contents(file, false).map_err(|error| match error {
        VerifyError::Seek(error) => SnapshotError::from(error),
        VerifyError::NewerVersion => SnapshotError::NewerVersion,
        _ => SnapshotError::CorruptSnapshot,
    })
}

/// The helper's wire protocol reports native OS errors, unlike the coarse
/// engine loader. Share all format/checksum validation without erasing them.
#[derive(Debug)]
pub enum VerifyError {
    CorruptSnapshot,
    NewerVersion,
    Io(io::Error),
    Seek(io::Error),
}

pub fn verify_file_stream_io(file: &File) -> Result<Header, VerifyError> {
    verify_stream_contents(file, true)
}

fn verify_stream_contents(mut file: &File, native_reads: bool) -> Result<Header, VerifyError> {
    let meta = file.metadata().map_err(|_| VerifyError::CorruptSnapshot)?;
    let size = meta.len();
    if size < 8 {
        return Err(VerifyError::CorruptSnapshot);
    }
    file.seek(SeekFrom::Start(0)).map_err(VerifyError::Seek)?;
    let mut hbuf = [0u8; HEADER_SIZE];
    file.read_exact(&mut hbuf[..8]).map_err(VerifyError::Io)?;
    // A future format may use a different header size: identify its version
    // before applying any v5 layout/checksum requirements.
    if hbuf[..4] == MAGIC && read_u32_le(&hbuf, 4) > VERSION {
        return Err(VerifyError::NewerVersion);
    }
    if size < HEADER_SIZE as u64 {
        return Err(VerifyError::CorruptSnapshot);
    }
    file.read_exact(&mut hbuf[8..]).map_err(VerifyError::Io)?;
    let h = Header::decode(&hbuf).map_err(|_| VerifyError::CorruptSnapshot)?;
    if h.payload_len + (HEADER_SIZE as u64) != size {
        return Err(VerifyError::CorruptSnapshot);
    }
    let mut hasher = Xxh64::new(0);
    let mut chunk = vec![0u8; 64 << 10];
    let mut remaining = h.payload_len;
    while remaining > 0 {
        let want = (remaining as usize).min(chunk.len());
        let got = match file.read(&mut chunk[..want]) {
            Ok(got) => got,
            Err(error) if native_reads && error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(VerifyError::Io(error)),
        };
        if got == 0 {
            return Err(VerifyError::CorruptSnapshot);
        }
        hasher.update(&chunk[..got]);
        remaining -= got as u64;
    }
    if hasher.digest() != h.checksum {
        return Err(VerifyError::CorruptSnapshot);
    }
    Ok(h)
}

pub struct Loaded {
    pub view: View,
    pub from_backup: bool,
}

/// Loads `<dir>/snapshot.fndt` (or `.bak`) using a caller-supplied mapper
/// (`findit-sys::mmap::map_file` in production).
/// Preserves a newer file as `.newer`; deletes corrupt files and falls back to `.bak`.
pub fn load_with<F>(dir: &Path, mut map_fn: F) -> Result<Loaded, SnapshotError>
where
    F: FnMut(&Path, bool) -> Result<Arc<dyn SnapshotBytes>, SnapshotError>,
{
    let _ = fs::remove_file(dir.join(TMP_NAME));
    let mut corrupt = false;
    let mut warned_newer = false;
    for (i, name) in [FILE_NAME, BAK_NAME].iter().enumerate() {
        let path = dir.join(name);
        if !path.exists() {
            continue;
        }
        let res = map_fn(&path, true).and_then(|b| parse_bytes(b, false));
        match res {
            Ok(view) => {
                return Ok(Loaded {
                    view,
                    from_backup: i == 1,
                });
            }
            Err(SnapshotError::NotFound) => continue,
            Err(SnapshotError::NewerVersion) => {
                // Atomic replacement keeps the original intact if rename fails.
                fs::rename(&path, dir.join(format!("{name}.newer")))?;
                if !warned_newer {
                    eprintln!("snapshot: preserved newer format as .newer");
                    warned_newer = true;
                }
                continue;
            }
            Err(SnapshotError::CorruptSnapshot) => {
                corrupt = true;
                let _ = fs::remove_file(&path);
                continue;
            }
            Err(e) => return Err(e),
        }
    }
    if corrupt {
        Err(SnapshotError::CorruptSnapshot)
    } else {
        Err(SnapshotError::NotFound)
    }
}

/// Read-only loader (`engine.zig:789 loadReadOnly`): maps `snapshot.fndt`, then
/// `.bak`, **without deleting** a stray `.tmp` or a corrupt file. The CLI and the
/// helper only read the app's directory. Returns `CorruptSnapshot` if every
/// candidate that exists is corrupt, `NotFound` if none exists.
pub fn load_read_only_with<F>(dir: &Path, mut map_fn: F) -> Result<Loaded, SnapshotError>
where
    F: FnMut(&Path, bool) -> Result<Arc<dyn SnapshotBytes>, SnapshotError>,
{
    let mut corrupt = false;
    for (i, name) in [FILE_NAME, BAK_NAME].iter().enumerate() {
        let path = dir.join(name);
        match map_fn(&path, true).and_then(|b| parse_bytes(b, false)) {
            Ok(view) => {
                return Ok(Loaded {
                    view,
                    from_backup: i == 1,
                });
            }
            Err(SnapshotError::NotFound | SnapshotError::NewerVersion) => continue,
            Err(SnapshotError::CorruptSnapshot) => {
                corrupt = true;
                continue;
            }
            Err(e) => return Err(e),
        }
    }
    if corrupt {
        Err(SnapshotError::CorruptSnapshot)
    } else {
        Err(SnapshotError::NotFound)
    }
}

/// `index/roots.scope` (plan §2.3): the configured roots, NUL-joined.
pub const ROOTS_SCOPE_NAME: &str = "roots.scope";
/// The FSEvents cursor file that `prepare_roots_scope` invalidates with the snapshot.
pub const FSEVENTS_CURSOR_NAME: &str = "fsevents.cursor";

/// Encodes `roots` exactly as Zig does (`std.mem.join(..., "\x00", roots)`).
pub fn encode_roots_scope(roots: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for (i, r) in roots.iter().enumerate() {
        if i > 0 {
            out.push(0);
        }
        out.extend_from_slice(r);
    }
    out
}

/// Port of `engine.zig:prepareSnapshotRoots`. If `<dir>/roots.scope` equals the
/// encoded roots, returns `Ok(true)` and touches nothing. Otherwise deletes
/// `snapshot.fndt`, `.bak`, `.tmp` and `fsevents.cursor`, writes the new scope
/// through a `.tmp` + rename, and returns `Ok(false)`.
///
/// A previous file larger than the current encoding counts as a mismatch
/// (Zig reads with `max_bytes = current.len`, so `FileTooBig` → rewrite).
pub fn prepare_roots_scope(dir: &Path, roots: &[&[u8]]) -> io::Result<bool> {
    let current = encode_roots_scope(roots);
    let scope_path = dir.join(ROOTS_SCOPE_NAME);
    match fs::read(&scope_path) {
        Ok(prev) if prev == current => return Ok(true),
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    for name in [FILE_NAME, BAK_NAME, TMP_NAME, FSEVENTS_CURSOR_NAME] {
        match fs::remove_file(dir.join(name)) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    let tmp = dir.join(unique_tmp_name(ROOTS_SCOPE_NAME));
    let written = (|| {
        let mut f = File::create(&tmp)?;
        f.write_all(&current)?;
        fsync(&f)?;
        fs::rename(&tmp, &scope_path)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written?;
    Ok(false)
}

// ---------------------------------------------------------------------------
// Per-process temporary names (M2-104)
//
// A writer stages every replacement as `<base>.<pid>.<nonce>.tmp` and renames it
// into place. A writer that dies mid-write (SIGKILL, power loss) leaves only a
// file that names its owner, so the next writer — which holds `writer.lock` —
// can tell a dead writer's debris from a live one's work and remove it.

/// `<base>.<pid>.<16 hex>.tmp`: unique per process and per call.
pub fn unique_tmp_name(base: &str) -> String {
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    // `RandomState` keys come from the OS random source; the sequence makes two
    // calls in one process distinct even with one key.
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u64(SEQ.fetch_add(1, Ordering::Relaxed));
    h.write_u128(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos()),
    );
    format!("{base}.{}.{:016x}.tmp", std::process::id(), h.finish())
}

/// The owning pid of a [`unique_tmp_name`] file name, if `name` is one.
pub fn tmp_owner(name: &str) -> Option<u32> {
    let stem = name.strip_suffix(".tmp")?;
    let (rest, nonce) = stem.rsplit_once('.')?;
    let (base, pid) = rest.rsplit_once('.')?;
    if base.is_empty()
        || nonce.len() != 16
        || !nonce.bytes().all(|b| b.is_ascii_hexdigit())
        || pid.is_empty()
        || !pid.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    pid.parse().ok()
}

/// Removes temporaries in `dir` left by writers that no longer run: the legacy
/// fixed names (`snapshot.fndt.tmp`, `roots.scope.tmp`) and every
/// [`unique_tmp_name`] file whose owner `alive` reports dead. Temporaries of
/// this process and of live processes are kept. Call it only while holding
/// `writer.lock`. Returns how many files were removed.
pub fn remove_stale_tmps(dir: &Path, alive: &dyn Fn(u32) -> bool) -> io::Result<usize> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e),
    };
    let me = std::process::id();
    let mut removed = 0;
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let legacy = name == TMP_NAME || name == "roots.scope.tmp";
        let stale = legacy || tmp_owner(name).is_some_and(|pid| pid != me && !alive(pid));
        if stale && entry.file_type().is_ok_and(|t| t.is_file()) {
            match fs::remove_file(entry.path()) {
                Ok(()) => removed += 1,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
    }
    Ok(removed)
}

/// Removes this process's own [`unique_tmp_name`] files in `dir` (a writer that
/// is exiting on a signal after its snapshot writes have stopped).
pub fn remove_own_tmps(dir: &Path) -> io::Result<usize> {
    let me = std::process::id();
    remove_matching(dir, |name| tmp_owner(name) == Some(me))
}

fn remove_matching(dir: &Path, pred: impl Fn(&str) -> bool) -> io::Result<usize> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e),
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        if entry.file_name().to_str().is_some_and(&pred)
            && entry.file_type().is_ok_and(|t| t.is_file())
            && fs::remove_file(entry.path()).is_ok()
        {
            removed += 1;
        }
    }
    Ok(removed)
}

// ---------------------------------------------------------------------------
// Writer (`serialize`, `build`, `write_stream`, `commit_tmp`, `write_file`)

struct Sink<'f> {
    buf: Vec<u8>,
    file: Option<&'f mut File>,
    limit: usize,
    pos: u64,
    hasher: Xxh64,
    hashing: bool,
}

impl<'f> Sink<'f> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        if self.hashing {
            self.hasher.update(bytes);
        }
        self.pos += bytes.len() as u64;
        if self.file.is_some() {
            if self.buf.len() + bytes.len() > self.limit {
                self.flush()?;
            }
            if bytes.len() >= self.limit {
                return self.file.as_mut().unwrap().write_all(bytes);
            }
        }
        self.buf.extend_from_slice(bytes);
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(f) = &mut self.file
            && !self.buf.is_empty()
        {
            f.write_all(&self.buf)?;
            self.buf.clear();
        }
        Ok(())
    }

    fn pad8(&mut self) -> io::Result<()> {
        const ZEROS: [u8; 8] = [0; 8];
        let r = (self.pos % 8) as usize;
        if r != 0 {
            self.write(&ZEROS[..8 - r])?;
        }
        Ok(())
    }

    fn begin_section(&mut self, h: &mut Header, id: SectionId) -> io::Result<()> {
        self.pad8()?;
        h.sections[id as usize].off = self.pos;
        Ok(())
    }

    fn end_section(&self, h: &mut Header, id: SectionId) {
        let s = &mut h.sections[id as usize];
        s.len = self.pos - s.off;
    }
}

fn estimate(idx: &Index, fsevents: &[u8], repos: &[u8], tags: &[u8]) -> usize {
    let total = (idx.count() as usize) + 1;
    let tri_keys = idx.snap.tri_key_count() + idx.tri.len();
    let bi_keys = idx.snap.bi_key_count() + idx.bi.len();
    let names = idx.snap.names().len() + idx.names.len();
    HEADER_SIZE
        + names
        + total * RECORD_SIZE
        + 64
        + tri_keys * 8
        + ((idx.tri_postings + idx.snap.tri_postings) as usize) * 4
        + bi_keys * 6
        + ((idx.bi_postings + idx.snap.bi_postings) as usize) * 4
        + total * 12
        + RECENTS_KEEP * RECENT_ENTRY_SIZE
        + fsevents.len()
        + repos.len()
        + tags.len()
        + 16 * 16
}

struct SerializeOptions {
    created_ms: u64,
    #[cfg(test)]
    cached_postings: bool,
}

impl SerializeOptions {
    fn tri(&self, reader: &crate::index::PostingReader<'_>, key: u32, out: &mut Vec<u32>) {
        #[cfg(test)]
        if self.cached_postings {
            reader.tri_merged_into(key, out);
            return;
        }
        reader.tri_merged_uncached(key, out);
    }
    fn bi(&self, reader: &crate::index::PostingReader<'_>, key: u16, out: &mut Vec<u32>) {
        #[cfg(test)]
        if self.cached_postings {
            reader.bi_merged_into(key, out);
            return;
        }
        reader.bi_merged_uncached(key, out);
    }
}

fn serialize(
    sink: &mut Sink<'_>,
    idx: &Index,
    snapshot_gen: u64,
    fsevents: &[u8],
    repos: &[u8],
    tags: &[u8],
) -> io::Result<Header> {
    let created_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    serialize_with_options(
        sink,
        idx,
        snapshot_gen,
        fsevents,
        repos,
        tags,
        SerializeOptions {
            created_ms,
            #[cfg(test)]
            cached_postings: false,
        },
    )
}

fn serialize_with_options(
    sink: &mut Sink<'_>,
    idx: &Index,
    snapshot_gen: u64,
    fsevents: &[u8],
    repos: &[u8],
    tags: &[u8],
    options: SerializeOptions,
) -> io::Result<Header> {
    let mut h = Header {
        snapshot_gen,
        created_ms: options.created_ms,
        ..Header::default()
    };
    let zero_header = [0u8; HEADER_SIZE];
    sink.write(&zero_header)?;
    sink.hashing = true;

    let n = idx.count();
    let total = (n as usize) + 1;

    // 1. names
    let mut roots = Vec::new();
    let mut dead = 0u32;
    sink.begin_section(&mut h, SectionId::Names)?;
    for id in 1..=n {
        if let Some(r) = idx.get(id) {
            sink.write(idx.name(&r))?;
            match r.kind {
                Kind::File => h.file_count += 1,
                Kind::Dir => h.dir_count += 1,
                Kind::Package => h.package_count += 1,
                Kind::Symlink => h.symlink_count += 1,
                Kind::Unknown => {}
            }
            if r.parent_id == 0 {
                roots.push(id);
            }
        } else {
            dead += 1;
        }
    }
    sink.end_section(&mut h, SectionId::Names);
    h.dead_count = dead;
    h.record_count = total as u32;
    h.root_count = roots.len() as u32;

    // 2. records
    let zero_rec = [0u8; RECORD_SIZE];
    let mut rec_buf = [0u8; RECORD_SIZE];
    sink.begin_section(&mut h, SectionId::Records)?;
    sink.write(&zero_rec)?;
    let mut name_off = 0u32;
    for id in 1..=n {
        if let Some(mut r) = idx.get(id) {
            let nm_len = idx.name(&r).len();
            r.name_off = name_off;
            r.name_len = nm_len as u16;
            name_off += nm_len as u32;
            encode_record(&r, &mut rec_buf);
            sink.write(&rec_buf)?;
        } else {
            sink.write(&zero_rec)?;
        }
    }
    sink.end_section(&mut h, SectionId::Records);

    // 3. roots
    sink.begin_section(&mut h, SectionId::Roots)?;
    for &rid in &roots {
        sink.write(&rid.to_le_bytes())?;
    }
    sink.end_section(&mut h, SectionId::Roots);

    let posting_reader = idx.posting_reader();

    // 4. trigram CSR
    {
        let keys = idx.all_tri_keys();
        sink.begin_section(&mut h, SectionId::TriKeys)?;
        for &k in &keys {
            sink.write(&k.to_le_bytes())?;
        }
        sink.end_section(&mut h, SectionId::TriKeys);

        let mut offs = vec![0u32; if keys.is_empty() { 0 } else { keys.len() + 1 }];
        sink.begin_section(&mut h, SectionId::TriIds)?;
        let ids_base = sink.pos;
        let mut postings = 0u64;
        let mut list = Vec::new();
        let mut vbuf = [0u8; 16];
        for (i, &k) in keys.iter().enumerate() {
            offs[i] = (sink.pos - ids_base) as u32;
            options.tri(&posting_reader, k, &mut list);
            postings += list.len() as u64;
            let clen = varint::encode(&mut vbuf, list.len() as u32);
            sink.write(&vbuf[..clen])?;
            let mut prev = 0u32;
            for &v in &list {
                let glen = varint::encode(&mut vbuf, v - prev);
                sink.write(&vbuf[..glen])?;
                prev = v;
            }
        }
        if !keys.is_empty() {
            offs[keys.len()] = (sink.pos - ids_base) as u32;
        }
        sink.end_section(&mut h, SectionId::TriIds);
        h.tri_postings = postings;

        sink.begin_section(&mut h, SectionId::TriOffs)?;
        for &o in &offs {
            sink.write(&o.to_le_bytes())?;
        }
        sink.end_section(&mut h, SectionId::TriOffs);
    }

    // 5. bigram CSR
    {
        let keys = idx.all_bi_keys();
        sink.begin_section(&mut h, SectionId::BiKeys)?;
        for &k in &keys {
            sink.write(&k.to_le_bytes())?;
        }
        sink.end_section(&mut h, SectionId::BiKeys);

        let mut offs = vec![0u32; if keys.is_empty() { 0 } else { keys.len() + 1 }];
        sink.begin_section(&mut h, SectionId::BiIds)?;
        let ids_base = sink.pos;
        let mut postings = 0u64;
        let mut list = Vec::new();
        let mut vbuf = [0u8; 16];
        for (i, &k) in keys.iter().enumerate() {
            offs[i] = (sink.pos - ids_base) as u32;
            options.bi(&posting_reader, k, &mut list);
            postings += list.len() as u64;
            let clen = varint::encode(&mut vbuf, list.len() as u32);
            sink.write(&vbuf[..clen])?;
            let mut prev = 0u32;
            for &v in &list {
                let glen = varint::encode(&mut vbuf, v - prev);
                sink.write(&vbuf[..glen])?;
                prev = v;
            }
        }
        if !keys.is_empty() {
            offs[keys.len()] = (sink.pos - ids_base) as u32;
        }
        sink.end_section(&mut h, SectionId::BiIds);
        h.bi_postings = postings;

        sink.begin_section(&mut h, SectionId::BiOffs)?;
        for &o in &offs {
            sink.write(&o.to_le_bytes())?;
        }
        sink.end_section(&mut h, SectionId::BiOffs);
    }

    // 6. path hash table
    {
        let mut pairs: Vec<(u64, u32)> = Vec::with_capacity(total - 1 - (dead as usize));
        let mut pbuf = [0u8; 4096];
        for id in 1..=n {
            if idx.get(id).is_none() {
                continue;
            }
            if let Ok(p) = idx.write_path(id, &mut pbuf) {
                pairs.push((path_hash(p), id));
            }
        }
        pairs.sort_unstable();
        sink.begin_section(&mut h, SectionId::PathHash)?;
        for &(ph, _) in &pairs {
            sink.write(&ph.to_le_bytes())?;
        }
        sink.end_section(&mut h, SectionId::PathHash);

        sink.begin_section(&mut h, SectionId::PathIds)?;
        for &(_, pid) in &pairs {
            sink.write(&pid.to_le_bytes())?;
        }
        sink.end_section(&mut h, SectionId::PathIds);
    }

    // 7. recents
    sink.begin_section(&mut h, SectionId::Recents)?;
    let mut rbuf = [0u8; RECENT_ENTRY_SIZE];
    for r in idx.exact_recent_list() {
        encode_recent_entry(r, &mut rbuf);
        sink.write(&rbuf)?;
    }
    sink.end_section(&mut h, SectionId::Recents);

    // 8. fsevents, repos, tags
    sink.begin_section(&mut h, SectionId::FsEvents)?;
    sink.write(fsevents)?;
    sink.end_section(&mut h, SectionId::FsEvents);

    sink.begin_section(&mut h, SectionId::Repos)?;
    sink.write(repos)?;
    sink.end_section(&mut h, SectionId::Repos);

    sink.begin_section(&mut h, SectionId::Tags)?;
    sink.write(tags)?;
    sink.end_section(&mut h, SectionId::Tags);

    sink.pad8()?;
    h.payload_len = sink.pos - (HEADER_SIZE as u64);
    h.checksum = sink.hasher.digest();
    Ok(h)
}

/// Serializes `idx` into an in-memory snapshot byte vector.
pub fn build(
    idx: &Index,
    snapshot_gen: u64,
    fsevents: &[u8],
    repos: &[u8],
    tags: &[u8],
) -> Vec<u8> {
    let cap = estimate(idx, fsevents, repos, tags);
    let mut sink = Sink {
        buf: Vec::with_capacity(cap),
        file: None,
        limit: usize::MAX,
        pos: 0,
        hasher: Xxh64::new(0),
        hashing: false,
    };
    let h = serialize(&mut sink, idx, snapshot_gen, fsevents, repos, tags)
        .expect("in-memory serialize");
    let mut hbuf = [0u8; HEADER_SIZE];
    h.encode(&mut hbuf);
    sink.buf[..HEADER_SIZE].copy_from_slice(&hbuf);
    sink.buf
}

/// Streams the snapshot into `<dir>/<name>` through a `STREAM_BUFFER`-byte buffer,
/// patches the header, and fsyncs. Returns the file size in bytes.
pub fn write_stream(
    dir: &Path,
    name: &str,
    idx: &Index,
    snapshot_gen: u64,
    fsevents: &[u8],
    repos: &[u8],
    tags: &[u8],
) -> io::Result<u64> {
    let path = dir.join(name);
    let mut f = File::create(&path)?;
    let mut sink = Sink {
        buf: Vec::with_capacity(STREAM_BUFFER.min(1 << 20)),
        file: Some(&mut f),
        limit: STREAM_BUFFER,
        pos: 0,
        hasher: Xxh64::new(0),
        hashing: false,
    };
    let h = serialize(&mut sink, idx, snapshot_gen, fsevents, repos, tags)?;
    sink.flush()?;
    let pos = sink.pos;
    drop(sink);

    let mut hbuf = [0u8; HEADER_SIZE];
    h.encode(&mut hbuf);
    f.seek(SeekFrom::Start(0))?;
    f.write_all(&hbuf)?;
    fsync(&f)?;
    Ok(pos)
}

/// `fsync(2)`, exactly what Zig's `File.sync` issues (`snapshot.zig:640,655,665`).
/// `std::fs::File::sync_all` would be `F_FULLFSYNC` on Apple targets: a
/// different durability contract and ~10 ms per call on APFS.
pub fn fsync(f: &File) -> io::Result<()> {
    if std::env::var_os("FINDIT_COMPACT_TRACE").is_some() {
        eprint!("fsync ");
    }
    rustix::fs::fsync(f).map_err(io::Error::from)
}

/// Moves `snapshot.fndt.tmp` into place, retaining the previous file as `.bak`.
pub fn commit_tmp(dir: &Path) -> io::Result<()> {
    commit_tmp_named(dir, TMP_NAME)
}

/// Moves `<dir>/<tmp_name>` (already fsynced) into place as `snapshot.fndt`,
/// retaining the previous file as `.bak`, then fsyncs the directory.
pub fn commit_tmp_named(dir: &Path, tmp_name: &str) -> io::Result<()> {
    let main_path = dir.join(FILE_NAME);
    let bak_path = dir.join(BAK_NAME);
    let tmp_path = dir.join(tmp_name);
    match fs::rename(&main_path, &bak_path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    fs::rename(&tmp_path, &main_path)?;
    if let Ok(d) = File::open(dir) {
        let _ = fsync(&d);
    }
    Ok(())
}

/// Writes `buf` to `<dir>/snapshot.fndt` atomically: tmp, fsync, keep `.bak`, rename.
pub fn write_file(dir: &Path, buf: &[u8]) -> io::Result<()> {
    let tmp = unique_tmp_name(FILE_NAME);
    let written = (|| {
        let mut f = File::create(dir.join(&tmp))?;
        f.write_all(buf)?;
        fsync(&f)?;
        commit_tmp_named(dir, &tmp)
    })();
    if written.is_err() {
        let _ = fs::remove_file(dir.join(&tmp));
    }
    written
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    fn cache_fixture() -> Index {
        let mut idx = Index::new();
        let root = idx.add_record(0, b"/posting-cache-fixture", Kind::Dir, 0, 0, 0);
        for group in 0..300 {
            for i in 0..80 {
                let name = format!("term{group:03}-{i:03}.txt");
                let id = idx.add_record(root, name.as_bytes(), Kind::File, 0, 1, 1);
                idx.emit_keys(name.as_bytes(), true);
                idx.flush_scratch(id);
            }
        }
        let bytes = build(&idx, 1, b"", b"", b"");
        idx.publish_snapshot(parse_slice(&bytes).unwrap());
        idx
    }

    #[test]
    fn snapshot_stream_preserves_ten_warmed_posting_keys() {
        let idx = cache_fixture();
        let tri: Vec<_> = idx
            .all_tri_keys()
            .into_iter()
            .filter(|&k| idx.snap.tri_bytes(k).len() >= 64)
            .take(5)
            .collect();
        let bi: Vec<_> = idx
            .all_bi_keys()
            .into_iter()
            .filter(|&k| idx.snap.bi_bytes(k).len() >= 64)
            .take(5)
            .collect();
        let reader = idx.posting_reader();
        let mut list = Vec::new();
        for k in tri {
            reader.tri_merged_into(k, &mut list);
        }
        for k in bi {
            reader.bi_merged_into(k, &mut list);
        }
        let before = idx.snap.postings.lock().unwrap().cached_keys();
        assert_eq!(before.len(), 10);
        let tmp = tempfile::tempdir().unwrap();
        write_stream(tmp.path(), "compacted.fndt", &idx, 2, b"", b"", b"").unwrap();
        let after = idx.snap.postings.lock().unwrap().cached_keys();
        assert_eq!(
            after, before,
            "bulk serialization must leave the search cache untouched"
        );
    }

    #[test]
    fn uncached_snapshot_is_byte_identical_to_cached_writer() {
        let mut idx = cache_fixture();
        let id = idx.add_record(1, b"term-frozen.txt", Kind::File, 0, 2, 2);
        idx.emit_keys(b"term-frozen.txt", true);
        idx.flush_scratch(id);
        idx.tombstone(2);
        idx.freeze();
        let id = idx.add_record(1, b"term-delta.txt", Kind::File, 0, 3, 3);
        idx.emit_keys(b"term-delta.txt", true);
        idx.flush_scratch(id);
        idx.tombstone(3);
        let bytes = |cached_postings| {
            let mut sink = Sink {
                buf: Vec::new(),
                file: None,
                limit: usize::MAX,
                pos: 0,
                hasher: Xxh64::new(0),
                hashing: false,
            };
            let h = serialize_with_options(
                &mut sink,
                &idx,
                7,
                b"events",
                b"repos",
                b"tags",
                SerializeOptions {
                    created_ms: 123456789,
                    cached_postings,
                },
            )
            .unwrap();
            let mut header = [0u8; HEADER_SIZE];
            h.encode(&mut header);
            sink.buf[..HEADER_SIZE].copy_from_slice(&header);
            sink.buf
        };
        assert_eq!(bytes(false), bytes(true));
    }

    #[test]
    fn header_size_and_empty_view() {
        let v = View::empty();
        assert_eq!(0, v.count());
        assert_eq!(0, v.tri_bytes(1).len());
        assert_eq!(0, v.tri_count(1));
        assert_eq!(0, v.bi_bytes(1).len());
        assert_eq!(0, v.bi_count(1));
    }

    #[test]
    fn root_discovery_uses_record_order_and_ignores_nonroot_table_entries() {
        let names = b"root-bchildroot-a";
        let names_off = HEADER_SIZE + 5 * RECORD_SIZE;
        let roots_off = (names_off + names.len() + 7) & !7;
        let mut bytes = vec![0; roots_off + 8];
        let mut header = Header {
            payload_len: (bytes.len() - HEADER_SIZE) as u64,
            record_count: 5,
            root_count: 2,
            dir_count: 2,
            file_count: 1,
            dead_count: 1,
            ..Header::default()
        };
        for (section, off, len) in [
            (SectionId::Records, HEADER_SIZE, 5 * RECORD_SIZE),
            (SectionId::Names, names_off, names.len()),
            (SectionId::Roots, roots_off, 8),
        ] {
            header.sections[section as usize].off = off as u64;
            header.sections[section as usize].len = len as u64;
        }
        let mut encoded = [0; HEADER_SIZE];
        header.encode(&mut encoded);
        bytes[..HEADER_SIZE].copy_from_slice(&encoded);
        let zero = decode_record(&[0; RECORD_SIZE]).unwrap();
        for (id, record) in [
            (
                1,
                Record {
                    name_len: 6,
                    kind: Kind::Dir,
                    ..zero
                },
            ),
            (
                2,
                Record {
                    parent_id: 1,
                    name_off: 6,
                    name_len: 5,
                    kind: Kind::File,
                    ..zero
                },
            ),
            (
                3,
                Record {
                    name_off: 11,
                    name_len: 6,
                    kind: Kind::Dir,
                    ..zero
                },
            ),
        ] {
            let mut encoded = [0; RECORD_SIZE];
            encode_record(&record, &mut encoded);
            let off = HEADER_SIZE + id * RECORD_SIZE;
            bytes[off..off + RECORD_SIZE].copy_from_slice(&encoded);
        }
        bytes[names_off..names_off + names.len()].copy_from_slice(names);
        // The accepted metadata omits root 1 and names nonroot 2. Zig's CLI
        // still uses records 1 then 3, never table order 3 then 2 or record 0/4.
        bytes[roots_off..roots_off + 4].copy_from_slice(&3u32.to_le_bytes());
        bytes[roots_off + 4..].copy_from_slice(&2u32.to_le_bytes());
        let view = parse_slice(&bytes).unwrap();
        let roots: Vec<_> = view
            .root_records()
            .map(|record| {
                &view.names()
                    [record.name_off as usize..record.name_off as usize + record.name_len as usize]
            })
            .collect();
        assert_eq!(roots, [b"root-b".as_slice(), b"root-a".as_slice()]);
    }

    #[test]
    fn snapshot_flipped_section_offsets_cannot_wrap_past_buffer_bounds() {
        let mut buf = vec![0u8; HEADER_SIZE + 8];
        let mut h = Header {
            payload_len: 8,
            ..Header::default()
        };
        h.sections[SectionId::Names as usize] = Section {
            off: HEADER_SIZE as u64,
            len: 8,
        };
        let mut hbuf = [0u8; HEADER_SIZE];
        h.encode(&mut hbuf);
        buf[..HEADER_SIZE].copy_from_slice(&hbuf);
        assert!(parse_slice(&buf).is_ok());

        h.sections[SectionId::Names as usize] = Section {
            off: u64::MAX - 7,
            len: 16,
        };
        h.encode(&mut hbuf);
        buf[..HEADER_SIZE].copy_from_slice(&hbuf);
        assert_eq!(
            Err(SnapshotError::CorruptSnapshot),
            parse_slice(&buf).map(|_| ())
        );

        h.sections[SectionId::Names as usize] = Section {
            off: buf.len() as u64,
            len: 8,
        };
        h.encode(&mut hbuf);
        buf[..HEADER_SIZE].copy_from_slice(&hbuf);
        assert_eq!(
            Err(SnapshotError::CorruptSnapshot),
            parse_slice(&buf).map(|_| ())
        );
    }

    #[test]
    fn large_snapshot_loads_on_an_xpc_sized_worker_stack() {
        let tmp = tempfile::tempdir().unwrap();
        let payload = vec![0u8; 2 << 20];
        let h = Header {
            payload_len: payload.len() as u64,
            checksum: xxh64(&payload, 0),
            ..Header::default()
        };
        let mut hbuf = [0u8; HEADER_SIZE];
        h.encode(&mut hbuf);
        let path = tmp.path().join(FILE_NAME);
        let mut f = File::create(&path).unwrap();
        f.write_all(&hbuf).unwrap();
        f.write_all(&payload).unwrap();
        drop(f);

        let path_clone = path.clone();
        let builder = thread::Builder::new().stack_size(512 << 10);
        let handle = builder
            .spawn(move || {
                let file = File::open(&path_clone).unwrap();
                verify_file_stream(&file).unwrap();
            })
            .unwrap();
        handle.join().unwrap();
    }

    #[test]
    fn snapshot_parse_rejects_bad_magic_and_bad_section_bounds() {
        let mut buf = vec![0u8; HEADER_SIZE + 64];
        assert_eq!(
            Err(SnapshotError::CorruptSnapshot),
            parse_slice(&buf).map(|_| ())
        );
        let mut h = Header {
            payload_len: 64,
            ..Header::default()
        };
        h.sections[SectionId::Records as usize] = Section {
            off: HEADER_SIZE as u64,
            len: 4096,
        };
        let mut hbuf = [0u8; HEADER_SIZE];
        h.encode(&mut hbuf);
        buf[..HEADER_SIZE].copy_from_slice(&hbuf);
        assert_eq!(
            Err(SnapshotError::CorruptSnapshot),
            parse_slice(&buf).map(|_| ())
        );
    }
}

#[cfg(test)]
mod tmp_name_tests {
    use super::*;

    #[test]
    fn unique_tmp_names_name_their_owner_and_never_repeat() {
        let a = unique_tmp_name(FILE_NAME);
        let b = unique_tmp_name(FILE_NAME);
        assert_ne!(a, b);
        assert!(
            a.starts_with("snapshot.fndt.") && a.ends_with(".tmp"),
            "{a}"
        );
        assert_eq!(Some(std::process::id()), tmp_owner(&a));
        assert_eq!(
            Some(std::process::id()),
            tmp_owner(&unique_tmp_name("7.fndt"))
        );
        assert_eq!(Some(42), tmp_owner("snapshot.fndt.42.00000000deadbeef.tmp"));
        for name in [
            TMP_NAME,
            "roots.scope.tmp",
            "snapshot.fndt",
            "snapshot.fndt.42.tmp",
            "snapshot.fndt.x42.00000000deadbeef.tmp",
            "snapshot.fndt.42.deadbeef.tmp",
            ".42.00000000deadbeef.tmp",
            "snapshot.fndt.42.0000000000000g00.tmp",
        ] {
            assert_eq!(None, tmp_owner(name), "{name}");
        }
    }

    #[test]
    fn stale_cleanup_removes_dead_and_legacy_temporaries_only() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let me = std::process::id();
        let dead = format!("snapshot.fndt.{}.00000000000000aa.tmp", me + 1);
        let live = format!("snapshot.fndt.{}.00000000000000bb.tmp", me + 2);
        let mine = unique_tmp_name(FILE_NAME);
        let dead_scope = format!("roots.scope.{}.00000000000000cc.tmp", me + 1);
        let keep = [
            "snapshot.fndt",
            "snapshot.fndt.bak",
            "notes.tmp",
            "content.sqlite",
        ];
        for name in [
            TMP_NAME,
            "roots.scope.tmp",
            &dead,
            &live,
            &mine,
            &dead_scope,
        ]
        .into_iter()
        .chain(keep)
        {
            fs::write(dir.join(name), b"x").unwrap();
        }
        let alive = move |pid: u32| pid == me + 2;
        assert_eq!(4, remove_stale_tmps(dir, &alive).unwrap());
        for gone in [TMP_NAME, "roots.scope.tmp", &dead, &dead_scope] {
            assert!(!dir.join(gone).exists(), "{gone} must be removed");
        }
        for kept in [live.as_str(), mine.as_str()].into_iter().chain(keep) {
            assert!(dir.join(kept).exists(), "{kept} must be kept");
        }
        assert_eq!(1, remove_own_tmps(dir).unwrap());
        assert!(!dir.join(&mine).exists() && dir.join(&live).exists());
        assert_eq!(0, remove_stale_tmps(&dir.join("absent"), &alive).unwrap());
    }

    #[test]
    fn write_file_and_roots_scope_leave_no_temporaries() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let names = || {
            let mut names: Vec<_> = fs::read_dir(dir)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        };
        write_file(dir, b"first").unwrap();
        write_file(dir, b"second").unwrap();
        assert_eq!(vec![FILE_NAME, BAK_NAME], names());
        assert_eq!(b"second".as_slice(), fs::read(dir.join(FILE_NAME)).unwrap());
        assert!(!prepare_roots_scope(dir, &[b"/a".as_slice()]).unwrap());
        assert_eq!(vec![ROOTS_SCOPE_NAME], names());
    }
}
