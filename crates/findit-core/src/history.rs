//! Rename / delete / create lineage (`engine/src/history.zig`).

use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use xxhash_rust::xxh64::xxh64;

use crate::score::{path_basename, path_dirname};
use crate::text::fold;

pub const DEFAULT_CAP: usize = 50_000;
pub const LOG_NAME: &str = "history.log";
pub const MAGIC: &[u8; 4] = b"FHL1";
pub const DEDUPE_MS: u64 = 2_000;
pub const MAX_CHAIN: usize = 512;
const COMPACT_LOG_BYTES: u64 = 16 << 20;
const MAX_PAYLOAD_BYTES: usize = 29 + 2 * u16::MAX as usize;

/// CRC-32C (Castagnoli / iSCSI, polynomial `0x1EDC6F41`, reflected `0x82F63B78`)
/// matching `std.hash.crc.Crc32Iscsi.hash` in Zig.
const CRC32C_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0x82F6_3B78;
            } else {
                crc >>= 1;
            }
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

#[inline]
pub fn crc32c(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in bytes {
        let idx = ((crc as u8) ^ b) as usize;
        crc = (crc >> 8) ^ CRC32C_TABLE[idx];
    }
    !crc
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    Create = 0,
    Rename = 1,
    Delete = 2,
}

impl Kind {
    #[inline]
    pub const fn name(self) -> &'static str {
        match self {
            Kind::Create => "create",
            Kind::Rename => "rename",
            Kind::Delete => "delete",
        }
    }

    #[inline]
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Kind::Create),
            1 => Some(Kind::Rename),
            2 => Some(Kind::Delete),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub ts_ms: u64,
    pub kind: Kind,
    pub from_hash: u64,
    pub to_hash: u64,
    pub from_path: Vec<u8>,
    pub to_path: Vec<u8>,
}

#[inline]
pub fn hash_path(p: &[u8]) -> u64 {
    if p.is_empty() {
        0
    } else {
        xxh64(p, 0x4649_4e44)
    }
}

#[inline]
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub path: Vec<u8>,
    pub deleted: bool,
    pub hops: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OldMatch {
    pub path: Vec<u8>,
    pub old_base: Vec<u8>,
    pub deleted: bool,
    pub renamed: bool,
}

struct NameRow {
    folded: Vec<u8>,
    newest_first: u32,
}

struct HistoryInner {
    cap: usize,
    ring: VecDeque<Entry>,
    file: Option<File>,
    log_path: Option<PathBuf>,
    appended_since_rewrite: usize,
    pub recorded: u64,
    pub replayed: u64,
    pub deduped: u64,
    pub write_errors: u64,
    serial: u64,
    names_serial: u64,
    name_rows: Vec<NameRow>,
}

pub struct History {
    inner: Mutex<HistoryInner>,
}

impl History {
    pub fn init(cap: usize) -> Self {
        let c = cap.max(1);
        Self {
            inner: Mutex::new(HistoryInner {
                cap: c,
                ring: VecDeque::with_capacity(c.min(1024)),
                file: None,
                log_path: None,
                appended_since_rewrite: 0,
                recorded: 0,
                replayed: 0,
                deduped: 0,
                write_errors: 0,
                serial: 0,
                names_serial: u64::MAX,
                name_rows: Vec::new(),
            }),
        }
    }

    pub fn count(&self) -> u32 {
        self.inner.lock().unwrap().ring.len() as u32
    }

    pub fn replayed(&self) -> u64 {
        self.inner.lock().unwrap().replayed
    }

    pub fn deduped(&self) -> u64 {
        self.inner.lock().unwrap().deduped
    }

    pub fn entries_oldest_first(&self) -> Vec<Entry> {
        let guard = self.inner.lock().unwrap();
        guard.ring.iter().cloned().collect()
    }

    /// Opens (creating) `<dir>/history.log`, replays it into the ring and
    /// leaves the file positioned for appends. A corrupt tail is truncated.
    pub fn open(&self, dir: &Path) -> io::Result<()> {
        let mut guard = self.inner.lock().unwrap();
        guard.file = None;
        guard.log_path = None;
        guard.appended_since_rewrite = 0;

        fs::create_dir_all(dir)?;
        let log_path = dir.join(LOG_NAME);
        let mut f = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&log_path)?;

        let file_len = f.metadata()?.len();
        let mut reader = BufReader::new(&mut f);
        let mut magic = [0; 4];
        let valid_magic = match reader.read_exact(&mut magic) {
            Ok(()) => &magic == MAGIC,
            Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => false,
            Err(err) => return Err(err),
        };
        let mut good = MAGIC.len() as u64;
        let mut valid_entries = 0usize;
        if valid_magic {
            let mut payload = Vec::new();
            loop {
                let mut header = [0; 8];
                match reader.read_exact(&mut header) {
                    Ok(()) => {}
                    Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => break,
                    Err(err) => return Err(err),
                }
                let plen = u32::from_le_bytes(header[..4].try_into().unwrap()) as usize;
                let crc = u32::from_le_bytes(header[4..].try_into().unwrap());
                // Lengths are encoded as two u16s. Never allocate from an
                // untrusted u32 frame length or retain the whole legacy log.
                if !(29..=MAX_PAYLOAD_BYTES).contains(&plen) {
                    break;
                }
                payload.resize(plen, 0);
                match reader.read_exact(&mut payload) {
                    Ok(()) => {}
                    Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => break,
                    Err(err) => return Err(err),
                }
                if crc32c(&payload) != crc {
                    break;
                }
                let Some((ts_ms, kind, from, to)) = decode_payload(&payload) else {
                    break;
                };
                guard.push_locked(ts_ms, kind, from, to);
                guard.replayed += 1;
                valid_entries += 1;
                good += 8 + plen as u64;
            }
        }
        drop(reader);
        if !valid_magic {
            f.set_len(0)?;
            f.seek(SeekFrom::Start(0))?;
            f.write_all(MAGIC)?;
        } else if good != file_len {
            f.set_len(good)?;
        }
        f.seek(SeekFrom::Start(good))?;
        guard.file = Some(f);
        guard.log_path = Some(log_path);
        guard.appended_since_rewrite = 0;
        if (valid_entries > guard.ring.len() || file_len > COMPACT_LOG_BYTES)
            && guard.rewrite_log().is_err()
        {
            guard.write_errors += 1;
        }
        Ok(())
    }

    /// Called by engine maintenance, never by the append/query path.
    pub fn compact_log_if_due(&self) {
        let mut guard = self.inner.lock().unwrap();
        if guard.appended_since_rewrite < DEFAULT_CAP {
            return;
        }
        if guard.rewrite_log().is_err() {
            guard.write_errors += 1;
        }
    }

    /// Parses raw `history.log` bytes in-memory (without mutating the file),
    /// returning the valid entries and the valid byte length.
    pub fn parse_log_bytes(data: &[u8]) -> (Vec<Entry>, usize) {
        let mut entries = Vec::new();
        if data.len() < MAGIC.len() || &data[..MAGIC.len()] != MAGIC {
            return (entries, 0);
        }
        let mut good = MAGIC.len();
        let mut pos = MAGIC.len();
        while pos + 8 <= data.len() {
            let plen = u32::from_le_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]])
                as usize;
            let crc =
                u32::from_le_bytes([data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]]);
            let start = pos + 8;
            if plen < 29 || start + plen > data.len() {
                break;
            }
            let payload = &data[start..start + plen];
            if crc32c(payload) != crc {
                break;
            }
            let Some((ts_ms, kind, from, to)) = decode_payload(payload) else {
                break;
            };
            entries.push(Entry {
                ts_ms,
                kind,
                from_hash: hash_path(from),
                to_hash: hash_path(to),
                from_path: from.to_vec(),
                to_path: to.to_vec(),
            });
            pos = start + plen;
            good = pos;
        }
        (entries, good)
    }

    pub fn record_at(&self, ts_ms: u64, kind: Kind, from: &[u8], to: &[u8]) -> bool {
        let mut guard = self.inner.lock().unwrap();
        if let Some(n) = guard.ring.back()
            && n.kind == kind
            && n.from_hash == hash_path(from)
            && n.to_hash == hash_path(to)
            && ts_ms.saturating_sub(n.ts_ms) <= DEDUPE_MS
            && n.from_path == from
            && n.to_path == to
        {
            guard.deduped += 1;
            return false;
        }
        guard.push_locked(ts_ms, kind, from, to);
        guard.recorded += 1;
        if let Some(newest) = guard.ring.back().cloned() {
            guard.append_log(&newest);
        }
        true
    }

    pub fn record(&self, kind: Kind, from: &[u8], to: &[u8]) -> bool {
        self.record_at(now_ms(), kind, from, to)
    }

    /// Newest-first JSON lineage of the file currently (or last) known at `path`.
    pub fn lineage_json(&self, path: &[u8]) -> String {
        let guard = self.inner.lock().unwrap();
        let mut out = String::from("[");
        let mut cur = path.to_vec();
        let mut n = 0usize;
        for i in 0..guard.ring.len() {
            if n >= MAX_CHAIN {
                break;
            }
            let e = guard.entry_at(i);
            let hit = match e.kind {
                Kind::Rename => at_or_under(&cur, &e.to_path),
                Kind::Delete => at_or_under(&cur, &e.from_path),
                Kind::Create => e.to_path == cur,
            };
            if !hit {
                continue;
            }
            if n > 0 {
                out.push(',');
            }
            write_entry_json(&mut out, e);
            n += 1;
            if e.kind == Kind::Rename {
                let mut next = e.from_path.clone();
                next.extend_from_slice(&cur[e.to_path.len()..]);
                cur = next;
            }
            if e.kind == Kind::Create {
                break;
            }
        }
        out.push(']');
        out
    }

    /// Where did the file that used to live at `old_path` go? Follows renames forward in time.
    pub fn resolve(&self, old_path: &[u8]) -> Option<Resolved> {
        let guard = self.inner.lock().unwrap();
        guard.resolve_locked(old_path)
    }

    /// Old basenames whose folded form contains every `atoms` substring.
    pub fn match_old_basenames(&self, atoms: &[&[u8]]) -> Vec<OldMatch> {
        if atoms.is_empty() {
            return Vec::new();
        }
        let mut guard = self.inner.lock().unwrap();
        guard.ensure_names();
        let mut out: Vec<OldMatch> = Vec::new();
        for i in 0..guard.name_rows.len() {
            if out.len() >= 32 {
                break;
            }
            let folded = &guard.name_rows[i].folded;
            let newest_first = guard.name_rows[i].newest_first as usize;
            let ok = atoms.iter().all(|atom| {
                !atom.is_empty()
                    && folded.len() >= atom.len()
                    && memchr::memmem::find(folded, atom).is_some()
            });
            if !ok {
                continue;
            }
            let e = guard.entry_at(newest_first);
            let from_path = e.from_path.clone();
            let Some(resolved) = guard.resolve_locked(&from_path) else {
                continue;
            };
            if out.iter().any(|prev| prev.path == resolved.path) {
                continue;
            }
            let old_base = path_basename(&from_path);
            let new_base = path_basename(&resolved.path);
            let renamed = old_base != new_base;
            let folded_copy = guard.name_rows[i].folded.clone();
            out.push(OldMatch {
                path: resolved.path,
                old_base: folded_copy,
                deleted: resolved.deleted,
                renamed,
            });
        }
        out
    }
}

impl HistoryInner {
    fn entry_at(&self, newest_first: usize) -> &Entry {
        &self.ring[self.ring.len() - 1 - newest_first]
    }

    fn push_locked(&mut self, ts_ms: u64, kind: Kind, from: &[u8], to: &[u8]) {
        let e = Entry {
            ts_ms,
            kind,
            from_hash: hash_path(from),
            to_hash: hash_path(to),
            from_path: from.to_vec(),
            to_path: to.to_vec(),
        };
        if self.ring.len() == self.cap {
            self.ring.pop_front();
        }
        self.ring.push_back(e);
        self.serial = self.serial.wrapping_add(1);
    }

    fn append_log(&mut self, e: &Entry) {
        let Some(f) = &mut self.file else {
            return;
        };
        if write_log_entry(f, e).is_err() {
            self.write_errors += 1;
        } else {
            self.appended_since_rewrite = self.appended_since_rewrite.saturating_add(1);
        }
    }

    /// The original log and append handle remain untouched until rename.
    fn write_replacement(&self, tmp: &Path) -> io::Result<File> {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(tmp)?;
        // Buffered: searches wait on the history mutex for this rewrite, and
        // one write call per entry (up to 50,000) held it far too long.
        let mut out = io::BufWriter::with_capacity(1 << 20, &mut file);
        out.write_all(MAGIC)?;
        for entry in &self.ring {
            write_log_entry(&mut out, entry)?;
        }
        out.flush()?;
        drop(out);
        file.sync_all()?;
        // Open the replacement for append before rename, so no fallible open
        // remains after the original file is replaced.
        OpenOptions::new().read(true).append(true).open(tmp)
    }

    fn rewrite_log(&mut self) -> io::Result<()> {
        let Some(log_path) = &self.log_path else {
            return Ok(());
        };
        let tmp = log_path.with_file_name("history.log.tmp");
        let replacement = (|| {
            let file = self.write_replacement(&tmp)?;
            fs::rename(&tmp, log_path)?;
            Ok(file)
        })();
        match replacement {
            Ok(file) => {
                self.file = Some(file);
                self.appended_since_rewrite = 0;
                Ok(())
            }
            Err(err) => {
                let _ = fs::remove_file(&tmp);
                Err(err)
            }
        }
    }

    fn resolve_locked(&self, old_path: &[u8]) -> Option<Resolved> {
        let mut cur = old_path.to_vec();
        let mut deleted = false;
        let mut hops = 0u32;
        for e in &self.ring {
            if (hops as usize) >= MAX_CHAIN {
                break;
            }
            match e.kind {
                Kind::Rename => {
                    if at_or_under(&cur, &e.from_path) {
                        let mut next = e.to_path.clone();
                        next.extend_from_slice(&cur[e.from_path.len()..]);
                        cur = next;
                        deleted = false;
                        hops += 1;
                    }
                }
                Kind::Delete => {
                    if at_or_under(&cur, &e.from_path) {
                        deleted = true;
                        hops += 1;
                    }
                }
                Kind::Create => {
                    if e.to_path == cur {
                        deleted = false;
                        hops += 1;
                    }
                }
            }
        }
        if hops == 0 {
            return None;
        }
        Some(Resolved {
            path: cur,
            deleted,
            hops,
        })
    }

    fn ensure_names(&mut self) {
        if self.names_serial == self.serial {
            return;
        }
        self.name_rows.clear();
        for i in 0..self.ring.len() {
            let e = self.entry_at(i);
            if e.from_path.is_empty() {
                continue;
            }
            let base = path_basename(&e.from_path);
            if base.is_empty() {
                continue;
            }
            let mut fbuf = vec![0u8; base.len() * 4];
            let f_len = fold::fold(&mut fbuf, base).len();
            if f_len == 0 {
                continue;
            }
            fbuf.truncate(f_len);
            self.name_rows.push(NameRow {
                folded: fbuf,
                newest_first: i as u32,
            });
        }
        self.names_serial = self.serial;
    }
}

fn write_log_entry(f: &mut impl Write, e: &Entry) -> io::Result<()> {
    let from_len = e.from_path.len().min(u16::MAX as usize) as u16;
    let to_len = e.to_path.len().min(u16::MAX as usize) as u16;
    let plen: u32 = 29 + u32::from(from_len) + u32::from(to_len);
    let mut buf = Vec::with_capacity(8 + plen as usize);
    buf.extend_from_slice(&plen.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes()); // crc placeholder
    buf.extend_from_slice(&e.ts_ms.to_le_bytes());
    buf.push(e.kind as u8);
    buf.extend_from_slice(&e.from_hash.to_le_bytes());
    buf.extend_from_slice(&e.to_hash.to_le_bytes());
    buf.extend_from_slice(&from_len.to_le_bytes());
    buf.extend_from_slice(&to_len.to_le_bytes());
    buf.extend_from_slice(&e.from_path[..from_len as usize]);
    buf.extend_from_slice(&e.to_path[..to_len as usize]);
    let crc = crc32c(&buf[8..]);
    buf[4..8].copy_from_slice(&crc.to_le_bytes());
    f.write_all(&buf)
}

fn decode_payload(p: &[u8]) -> Option<(u64, Kind, &[u8], &[u8])> {
    if p.len() < 29 {
        return None;
    }
    let ts = u64::from_le_bytes([p[0], p[1], p[2], p[3], p[4], p[5], p[6], p[7]]);
    let kind = Kind::from_u8(p[8])?;
    let from_len = u16::from_le_bytes([p[25], p[26]]) as usize;
    let to_len = u16::from_le_bytes([p[27], p[28]]) as usize;
    if 29 + from_len + to_len != p.len() {
        return None;
    }
    Some((
        ts,
        kind,
        &p[29..29 + from_len],
        &p[29 + from_len..29 + from_len + to_len],
    ))
}

fn write_entry_json(out: &mut String, e: &Entry) {
    let from_s = String::from_utf8_lossy(&e.from_path);
    let to_s = String::from_utf8_lossy(&e.to_path);
    let from_json = serde_json::to_string(from_s.as_ref()).unwrap_or_else(|_| "\"\"".to_string());
    let to_json = serde_json::to_string(to_s.as_ref()).unwrap_or_else(|_| "\"\"".to_string());
    out.push_str(&format!(
        "{{\"ts_ms\":{},\"kind\":\"{}\",\"from\":{},\"to\":{}}}",
        e.ts_ms,
        e.kind.name(),
        from_json,
        to_json
    ));
}

#[inline]
fn at_or_under(path: &[u8], parent: &[u8]) -> bool {
    !parent.is_empty()
        && path.starts_with(parent)
        && (path.len() == parent.len() || path.get(parent.len()) == Some(&b'/'))
}

pub fn canonicalize(path: &[u8]) -> Vec<u8> {
    if path.is_empty() || path[0] != b'/' {
        return path.to_vec();
    }
    let Ok(s) = std::str::from_utf8(path) else {
        return path.to_vec();
    };
    if let Ok(r) = fs::canonicalize(s) {
        return r.to_string_lossy().into_owned().into_bytes();
    }
    let mut dir = path;
    while let Some(parent) = path_dirname(dir) {
        if let Ok(ps) = std::str::from_utf8(parent)
            && let Ok(r) = fs::canonicalize(ps)
        {
            let mut suffix = &path[parent.len()..];
            while suffix.first() == Some(&b'/') {
                suffix = &suffix[1..];
            }
            let mut out = r.to_string_lossy().into_owned().into_bytes();
            if !suffix.is_empty() {
                if out.last() != Some(&b'/') {
                    out.push(b'/');
                }
                out.extend_from_slice(suffix);
            }
            return out;
        }
        if parent.len() >= dir.len() {
            break;
        }
        dir = parent;
    }
    path.to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn p2_27_child_lookup_follows_ancestor_renames_with_component_boundaries() {
        let h = History::init(32);
        assert!(h.record_at(1, Kind::Create, b"", b"/r/docs/notes/report.md"));
        assert!(h.record_at(2, Kind::Rename, b"/r/docs/notes", b"/r/docs/reports"));
        assert!(h.record_at(3, Kind::Rename, b"/r/docs", b"/r/archive"));
        assert!(h.record_at(
            4,
            Kind::Rename,
            b"/r/archive/reports/report.md",
            b"/r/archive/reports/final.md"
        ));
        let found = h.resolve(b"/r/docs/notes/report.md").unwrap();
        assert_eq!(b"/r/archive/reports/final.md", found.path.as_slice());
        assert!(!found.deleted);
        assert!(h.resolve(b"/r/docs-other/report.md").is_none());
        let json = h.lineage_json(&found.path);
        assert!(json.contains("/r/docs/notes/report.md"));
        assert!(h.record_at(5, Kind::Delete, b"/r/archive/reports", b""));
        let gone = h.resolve(b"/r/docs/notes/report.md").unwrap();
        assert!(gone.deleted);
    }

    #[test]
    fn legacy_log_compacts_to_newest_50000_with_unchanged_encoding() {
        let tmp = tempfile::tempdir().unwrap();
        {
            let h = History::init(DEFAULT_CAP);
            h.open(tmp.path()).unwrap();
            for i in 0..120_000u64 {
                assert!(h.record_at(
                    i,
                    Kind::Create,
                    b"",
                    format!("/fixture/item-{i}").as_bytes()
                ));
            }
        }
        let h = History::init(DEFAULT_CAP);
        h.open(tmp.path()).unwrap();
        assert_eq!(h.replayed(), 120_000);
        let ring = h.entries_oldest_first();
        assert_eq!(ring.len(), DEFAULT_CAP);
        assert_eq!(ring.first().unwrap().ts_ms, 70_000);
        assert_eq!(ring.last().unwrap().ts_ms, 119_999);
        // This parser remains unchanged from the previous binary's encoding.
        let bytes = fs::read(tmp.path().join(LOG_NAME)).unwrap();
        let (entries, good) = History::parse_log_bytes(&bytes);
        assert_eq!(entries.len(), ring.len());
        assert_eq!(entries, ring);
        assert_eq!(good, bytes.len());
    }

    #[test]
    fn maintenance_compacts_only_after_default_cap_appends() {
        let tmp = tempfile::tempdir().unwrap();
        let h = History::init(32);
        h.open(tmp.path()).unwrap();
        for i in 0..DEFAULT_CAP - 1 {
            h.record_at(
                i as u64,
                Kind::Create,
                b"",
                format!("/fixture/{i}").as_bytes(),
            );
        }
        let log = tmp.path().join(LOG_NAME);
        let before = fs::read(&log).unwrap();
        h.compact_log_if_due();
        assert_eq!(fs::read(&log).unwrap(), before);
        h.record_at(DEFAULT_CAP as u64, Kind::Delete, b"/fixture/end", b"");
        h.compact_log_if_due();
        let (entries, good) = History::parse_log_bytes(&fs::read(&log).unwrap());
        assert_eq!(entries, h.entries_oldest_first());
        assert_eq!(entries.len(), 32);
        assert_eq!(good as u64, fs::metadata(&log).unwrap().len());
        h.record_at(DEFAULT_CAP as u64 + 1, Kind::Create, b"", b"/fixture/after");
        assert_eq!(
            History::parse_log_bytes(&fs::read(&log).unwrap()).0.len(),
            33
        );
    }

    #[test]
    fn rewrite_interrupted_before_rename_keeps_original() {
        let tmp = tempfile::tempdir().unwrap();
        let h = History::init(2);
        h.open(tmp.path()).unwrap();
        for i in 0..5 {
            h.record_at(i, Kind::Create, b"", format!("/fixture/{i}").as_bytes());
        }
        let log = tmp.path().join(LOG_NAME);
        let before = fs::read(&log).unwrap();
        let staged = tmp.path().join("history.log.tmp");
        // Stop after the real write/fsync/open step, before the atomic rename.
        drop(h.inner.lock().unwrap().write_replacement(&staged).unwrap());
        assert_eq!(fs::read(&log).unwrap(), before);
        assert_eq!(
            History::parse_log_bytes(&fs::read(staged).unwrap()).0,
            h.entries_oldest_first()
        );
        drop(h);
        let recovered = History::init(2);
        recovered.open(tmp.path()).unwrap();
        assert_eq!(recovered.replayed(), 5);
        assert_eq!(recovered.entries_oldest_first().last().unwrap().ts_ms, 4);
    }

    #[test]
    fn failed_rewrite_keeps_original_and_append_handle() {
        let tmp = tempfile::tempdir().unwrap();
        let h = History::init(2);
        h.open(tmp.path()).unwrap();
        for i in 0..5 {
            h.record_at(i, Kind::Create, b"", format!("/fixture/{i}").as_bytes());
        }
        let log = tmp.path().join(LOG_NAME);
        let before = fs::read(&log).unwrap();
        fs::create_dir(tmp.path().join("history.log.tmp")).unwrap();
        assert!(h.inner.lock().unwrap().rewrite_log().is_err());
        assert_eq!(fs::read(&log).unwrap(), before);
        h.record_at(5, Kind::Create, b"", b"/fixture/after");
        assert_eq!(
            History::parse_log_bytes(&fs::read(&log).unwrap()).0.len(),
            6
        );
        drop(h);
        let reopened = History::init(2);
        // Open-time rewrite failure is also best effort, preserving the log.
        reopened.open(tmp.path()).unwrap();
        assert_eq!(reopened.count(), 2);
        assert_eq!(
            History::parse_log_bytes(&fs::read(&log).unwrap()).0.len(),
            6
        );
        assert_eq!(reopened.inner.lock().unwrap().write_errors, 1);
    }

    #[test]
    fn streaming_parser_bounds_a_corrupt_frame_length() {
        let tmp = tempfile::tempdir().unwrap();
        let mut bytes = MAGIC.to_vec();
        bytes.extend_from_slice(&u32::MAX.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        let log = tmp.path().join(LOG_NAME);
        fs::write(&log, bytes).unwrap();
        let h = History::init(2);
        h.open(tmp.path()).unwrap();
        assert_eq!(h.count(), 0);
        assert_eq!(fs::read(log).unwrap(), MAGIC);
    }

    #[test]
    fn ring_evicts_oldest_and_keeps_order() {
        let h = History::init(3);
        assert!(h.record_at(1, Kind::Create, b"", b"/r/a"));
        assert!(h.record_at(2, Kind::Rename, b"/r/a", b"/r/b"));
        assert!(h.record_at(3, Kind::Rename, b"/r/b", b"/r/c"));
        assert!(h.record_at(4, Kind::Delete, b"/r/c", b""));
        assert_eq!(3, h.count());
        let entries = h.entries_oldest_first();
        assert_eq!(4, entries[2].ts_ms);
        assert_eq!(2, entries[0].ts_ms);
    }

    #[test]
    fn dedupe_within_window() {
        let h = History::init(8);
        assert!(h.record_at(100, Kind::Rename, b"/r/a", b"/r/b"));
        assert!(!h.record_at(150, Kind::Rename, b"/r/a", b"/r/b"));
        assert!(h.record_at(100 + DEDUPE_MS + 1, Kind::Rename, b"/r/a", b"/r/b"));
        assert_eq!(2, h.count());
        assert_eq!(1, h.deduped());
    }

    #[test]
    fn lineage_json_newest_first_follows_renames_back() {
        let h = History::init(16);
        assert!(h.record_at(10, Kind::Create, b"", b"/r/Draft.md"));
        assert!(h.record_at(20, Kind::Rename, b"/r/Draft.md", b"/r/Final.md"));
        assert!(h.record_at(25, Kind::Create, b"", b"/r/other.md"));
        assert!(h.record_at(30, Kind::Rename, b"/r/Final.md", b"/r/Final v2.md"));
        let js = h.lineage_json(b"/r/Final v2.md");
        assert_eq!(
            "[{\"ts_ms\":30,\"kind\":\"rename\",\"from\":\"/r/Final.md\",\"to\":\"/r/Final v2.md\"},\
             {\"ts_ms\":20,\"kind\":\"rename\",\"from\":\"/r/Draft.md\",\"to\":\"/r/Final.md\"},\
             {\"ts_ms\":10,\"kind\":\"create\",\"from\":\"\",\"to\":\"/r/Draft.md\"}]",
            js
        );
        assert_eq!("[]", h.lineage_json(b"/r/unknown"));
    }

    #[test]
    fn history_persists_replays_and_lookup_follows_a_b_c() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();

        {
            let h = History::init(100);
            h.open(dir).unwrap();
            assert!(h.record_at(1, Kind::Rename, b"/r/a", b"/r/b"));
            assert!(h.record_at(2, Kind::Rename, b"/r/b", b"/r/c"));
            assert!(h.record_at(3, Kind::Delete, b"/r/z", b""));
        }
        {
            let h = History::init(100);
            h.open(dir).unwrap();
            assert_eq!(3, h.replayed());
            assert_eq!(3, h.count());

            let r = h.resolve(b"/r/a").unwrap();
            assert_eq!(b"/r/c", r.path.as_slice());
            assert!(!r.deleted);
            assert_eq!(2, r.hops);

            let z = h.resolve(b"/r/z").unwrap();
            assert!(z.deleted);
            assert_eq!(b"/r/z", z.path.as_slice());

            assert!(h.resolve(b"/r/nope").is_none());

            assert!(h.record_at(4, Kind::Rename, b"/r/c", b"/r/d"));
        }
        {
            let log_path = dir.join(LOG_NAME);
            let f = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&log_path)
                .unwrap();
            let end = f.metadata().unwrap().len();
            f.set_len(end - 3).unwrap();
            drop(f);

            let h = History::init(100);
            h.open(dir).unwrap();
            assert_eq!(3, h.replayed());
            assert!(h.record_at(5, Kind::Rename, b"/r/c", b"/r/e"));
        }
        {
            let h = History::init(100);
            h.open(dir).unwrap();
            assert_eq!(4, h.replayed());
            let r = h.resolve(b"/r/a").unwrap();
            assert_eq!(b"/r/e", r.path.as_slice());
        }
    }

    #[test]
    fn old_basename_index_follows_renames_and_deletes() {
        let h = History::init(8);
        assert!(h.record_at(1, Kind::Rename, b"/r/Draft.md", b"/r/Final.md"));
        assert!(h.record_at(2, Kind::Rename, b"/r/Final.md", b"/r/Final v2.md"));
        assert!(h.record_at(3, Kind::Delete, b"/r/Ghost.md", b""));

        let draft = h.match_old_basenames(&[b"draft"]);
        assert_eq!(1, draft.len());
        assert_eq!(b"/r/Final v2.md", draft[0].path.as_slice());
        assert!(!draft[0].deleted);
        assert!(draft[0].renamed);

        let ghost = h.match_old_basenames(&[b"ghost"]);
        assert_eq!(1, ghost.len());
        assert!(ghost[0].deleted);
        assert!(!ghost[0].renamed);
        assert_eq!(b"/r/Ghost.md", ghost[0].path.as_slice());

        let fin = h.match_old_basenames(&[b"final", b"md"]);
        assert_eq!(1, fin.len());
        assert_eq!(b"/r/Final v2.md", fin[0].path.as_slice());

        let none = h.match_old_basenames(&[b"nope"]);
        assert!(none.is_empty());
    }
}
