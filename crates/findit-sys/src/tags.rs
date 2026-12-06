//! File tags (`tag:red`, `tag:invoice`, `engine/src/tags.zig`).
//!
//! macOS reads `com.apple.metadata:_kMDItemUserTags` and parses binary
//! (`bplist00`), XML, and newline-separated plists. Linux reads and writes
//! `user.xdg.tags` (UTF-8, comma-separated). Tag names are interned and the
//! snapshot v5 `tags` section is serialized and loaded here.

use std::collections::HashMap;

use findit_core::index::Index;

pub const XATTR_NAME: &str = "com.apple.metadata:_kMDItemUserTags";
pub const MAX_TAGS_PER_FILE: usize = 8;
pub const MAX_TAG_NAMES: usize = 255;
pub const MAX_XATTR_BYTES: usize = 8 * 1024;
pub const MAX_TAG_NAME_LEN: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TagSet {
    pub ids: [u8; MAX_TAGS_PER_FILE],
    pub n: u8,
}

impl TagSet {
    #[inline]
    pub fn has(&self, id: u8) -> bool {
        self.slice().contains(&id)
    }

    #[inline]
    pub fn add(&self, id: u8) -> Self {
        let mut out = *self;
        if (out.n as usize) < MAX_TAGS_PER_FILE && !out.has(id) {
            out.ids[out.n as usize] = id;
            out.n += 1;
        }
        out
    }

    #[inline]
    pub fn slice(&self) -> &[u8] {
        &self.ids[..self.n as usize]
    }
}

#[derive(Clone, Copy)]
pub struct RawTags {
    buf: [u8; MAX_TAGS_PER_FILE * MAX_TAG_NAME_LEN],
    offs: [u16; MAX_TAGS_PER_FILE],
    lens: [u8; MAX_TAGS_PER_FILE],
    pub n: u8,
    used: u16,
}

impl Default for RawTags {
    fn default() -> Self {
        Self {
            buf: [0; MAX_TAGS_PER_FILE * MAX_TAG_NAME_LEN],
            offs: [0; MAX_TAGS_PER_FILE],
            lens: [0; MAX_TAGS_PER_FILE],
            n: 0,
            used: 0,
        }
    }
}

impl RawTags {
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.n == 0
    }

    #[inline]
    pub fn name(&self, i: usize) -> &[u8] {
        let off = self.offs[i] as usize;
        let len = self.lens[i] as usize;
        &self.buf[off..off + len]
    }

    pub fn push(&mut self, raw: &[u8]) {
        if (self.n as usize) >= MAX_TAGS_PER_FILE {
            return;
        }
        let mut s = match raw.iter().position(|&b| b == b'\n') {
            Some(nl) => &raw[..nl],
            None => raw,
        };
        while let Some(&b) = s.first() {
            if matches!(b, b' ' | b'\t' | b'\r') {
                s = &s[1..];
            } else {
                break;
            }
        }
        while let Some(&b) = s.last() {
            if matches!(b, b' ' | b'\t' | b'\r') {
                s = &s[..s.len() - 1];
            } else {
                break;
            }
        }
        if s.is_empty() || s.len() > MAX_TAG_NAME_LEN {
            return;
        }
        let off = self.used as usize;
        if off + s.len() > self.buf.len() {
            return;
        }
        for (k, &b) in s.iter().enumerate() {
            self.buf[off + k] = b.to_ascii_lowercase();
        }
        let added = &self.buf[off..off + s.len()];
        for i in 0..(self.n as usize) {
            if self.name(i) == added {
                return;
            }
        }
        let idx = self.n as usize;
        self.offs[idx] = self.used;
        self.lens[idx] = s.len() as u8;
        self.n += 1;
        self.used += s.len() as u16;
    }
}

/// Reads and parses the Finder tags of `path`.
#[cfg(any(target_os = "macos", target_os = "ios"))]
pub fn read(path: &[u8]) -> RawTags {
    use std::ffi::{CString, c_void};
    const XATTR_NOFOLLOW: libc::c_int = 0x0001;

    let mut out = RawTags::default();
    if path.is_empty() || path.len() >= 1024 {
        return out;
    }
    let Ok(c_path) = CString::new(path) else {
        return out;
    };
    let Ok(c_name) = CString::new(XATTR_NAME) else {
        return out;
    };
    let mut vbuf = [0u8; MAX_XATTR_BYTES];
    // SAFETY: `c_path` and `c_name` are valid NUL-terminated C strings, and `vbuf`
    // is a writable stack buffer of length `MAX_XATTR_BYTES`.
    let n = unsafe {
        libc::getxattr(
            c_path.as_ptr(),
            c_name.as_ptr(),
            vbuf.as_mut_ptr() as *mut c_void,
            vbuf.len(),
            0,
            XATTR_NOFOLLOW,
        )
    };
    if n <= 0 {
        return out;
    }
    parse(&vbuf[..n as usize], &mut out);
    out
}

#[cfg(target_os = "linux")]
const USER_TAGS: &str = "user.xdg.tags";

/// Reads `user.xdg.tags`: UTF-8, comma-separated, trimmed, empties dropped, deduped.
#[cfg(target_os = "linux")]
pub fn read(path: &[u8]) -> RawTags {
    let mut out = RawTags::default();
    let Ok(bytes) = read_user_tags(path) else {
        return out;
    };
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return out;
    };
    for part in text.split(',') {
        let name = part.trim();
        if !name.is_empty() {
            out.push(name.as_bytes());
        }
    }
    out
}

/// Writes `user.xdg.tags` as a comma-separated list. Names are trimmed, empties
/// dropped, and case-insensitive duplicates removed.
#[cfg(target_os = "linux")]
pub fn write(path: &[u8], names: &[&str]) -> std::io::Result<()> {
    use std::ffi::CString;
    let c_path =
        CString::new(path).map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    let c_name = CString::new(USER_TAGS).map_err(|_| std::io::Error::other("bad xattr name"))?;
    let value = join_tag_names(names);
    let rc = if value.is_empty() {
        crate::xattr::remove(&c_path, &c_name)
    } else {
        crate::xattr::set(&c_path, &c_name, value.as_bytes())
    };
    if rc == 0 {
        return Ok(());
    }
    let err = std::io::Error::last_os_error();
    if value.is_empty() && err.raw_os_error() == Some(libc::ENODATA) {
        return Ok(());
    }
    Err(err)
}

#[cfg(target_os = "linux")]
fn read_user_tags(path: &[u8]) -> std::io::Result<Vec<u8>> {
    use std::ffi::CString;
    let c_path =
        CString::new(path).map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    let c_name = CString::new(USER_TAGS).map_err(|_| std::io::Error::other("bad xattr name"))?;
    crate::xattr::get(&c_path, &c_name)
}

#[cfg(target_os = "linux")]
fn join_tag_names(names: &[&str]) -> String {
    let mut kept = Vec::new();
    for name in names {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            continue;
        }
        if kept
            .iter()
            .any(|existing: &String| existing.eq_ignore_ascii_case(trimmed))
        {
            continue;
        }
        kept.push(trimmed.to_string());
    }
    kept.join(",")
}

#[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "linux")))]
pub fn read(_path: &[u8]) -> RawTags {
    RawTags::default()
}

/// Extracts tag strings from an `_kMDItemUserTags` xattr payload (`bplist00`, XML, or lines).
pub fn parse(bytes: &[u8], out: &mut RawTags) {
    if crate::plist::is_bplist(bytes) {
        let _ = crate::plist::bplist_strings(
            bytes,
            1024,
            MAX_TAGS_PER_FILE * 4,
            MAX_TAG_NAME_LEN * 4,
            false,
            |s| out.push(s),
        );
        return;
    }
    if crate::plist::is_xml_plist(bytes) {
        let _ = crate::plist::xml_strings(bytes, MAX_TAGS_PER_FILE * 4, false, |s| {
            out.push(s.as_bytes())
        });
        return;
    }
    for line in bytes.split(|&b| b == b'\n') {
        let mut s = line;
        while let Some(&b) = s.first() {
            if matches!(b, b' ' | b'\t' | b'\r' | 0) {
                s = &s[1..];
            } else {
                break;
            }
        }
        while let Some(&b) = s.last() {
            if matches!(b, b' ' | b'\t' | b'\r' | 0) {
                s = &s[..s.len() - 1];
            } else {
                break;
            }
        }
        if !s.is_empty() {
            out.push(s);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TagError {
    CorruptTags,
}

#[derive(Debug, Clone, Default)]
pub struct Table {
    pub names: Vec<Vec<u8>>,
    pub by_file: HashMap<u32, TagSet>,
}

impl Table {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn id_of(&self, folded: &[u8]) -> u8 {
        for (i, n) in self.names.iter().enumerate() {
            if n.as_slice() == folded {
                return (i + 1) as u8;
            }
        }
        0
    }

    pub fn intern(&mut self, folded: &[u8]) -> u8 {
        let existing = self.id_of(folded);
        if existing != 0 {
            return existing;
        }
        if self.names.len() >= MAX_TAG_NAMES {
            return 0;
        }
        self.names.push(folded.to_vec());
        self.names.len() as u8
    }

    pub fn get(&self, file_id: u32) -> Option<TagSet> {
        self.by_file.get(&file_id).copied()
    }

    pub fn has_tag(&self, file_id: u32, tag_id: u8) -> bool {
        self.by_file.get(&file_id).is_some_and(|s| s.has(tag_id))
    }

    pub fn forget(&mut self, file_id: u32) {
        self.by_file.remove(&file_id);
    }

    pub fn put(&mut self, file_id: u32, raw: &RawTags) {
        if raw.is_empty() {
            self.forget(file_id);
            return;
        }
        let mut set = TagSet::default();
        for i in 0..(raw.n as usize) {
            let id = self.intern(raw.name(i));
            if id != 0 {
                set = set.add(id);
            }
        }
        if set.n == 0 {
            self.forget(file_id);
            return;
        }
        self.by_file.insert(file_id, set);
    }

    pub fn tagged_count(&self) -> u32 {
        self.by_file.len() as u32
    }

    /// Serializes the tag table into the snapshot v5 `tags` section.
    /// File entries are sorted by `file_id` for deterministic output.
    pub fn serialize(&self, idx: &Index) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&(self.names.len() as u16).to_le_bytes());
        for name in &self.names {
            out.push(name.len() as u8);
            out.extend_from_slice(name);
        }
        let mut entries: Vec<(u32, TagSet)> = self
            .by_file
            .iter()
            .filter(|&(&fid, _)| idx.get(fid).is_some())
            .map(|(&fid, &set)| (fid, set))
            .collect();
        entries.sort_unstable_by_key(|&(fid, _)| fid);
        for (fid, set) in entries {
            out.extend_from_slice(&fid.to_le_bytes());
            out.push(set.n);
            out.extend_from_slice(set.slice());
        }
        out
    }

    /// Loads the snapshot v5 `tags` section.
    pub fn load(&mut self, bytes: &[u8], idx: &Index) -> Result<(), TagError> {
        if bytes.is_empty() {
            return Ok(());
        }
        if bytes.len() < 2 {
            return Err(TagError::CorruptTags);
        }
        let mut pos = 0usize;
        let names_count = u16::from_le_bytes([bytes[0], bytes[1]]) as usize;
        pos += 2;
        if names_count > MAX_TAG_NAMES {
            return Err(TagError::CorruptTags);
        }
        let mut fresh = Table::new();
        for _ in 0..names_count {
            if pos >= bytes.len() {
                return Err(TagError::CorruptTags);
            }
            let n = bytes[pos] as usize;
            pos += 1;
            if n == 0 || n > MAX_TAG_NAME_LEN || n > bytes.len() - pos {
                return Err(TagError::CorruptTags);
            }
            let id = fresh.intern(&bytes[pos..pos + n]);
            if id == 0 {
                return Err(TagError::CorruptTags);
            }
            pos += n;
        }
        while pos < bytes.len() {
            if pos + 5 > bytes.len() {
                return Err(TagError::CorruptTags);
            }
            let file_id =
                u32::from_le_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]]);
            let n = bytes[pos + 4] as usize;
            pos += 5;
            if n > MAX_TAGS_PER_FILE || n > bytes.len() - pos {
                return Err(TagError::CorruptTags);
            }
            let mut set = TagSet::default();
            for &id in &bytes[pos..pos + n] {
                if id == 0 || (id as usize) > fresh.names.len() {
                    return Err(TagError::CorruptTags);
                }
                set = set.add(id);
            }
            pos += n;
            if idx.get(file_id).is_some() {
                fresh.by_file.insert(file_id, set);
            }
        }
        *self = fresh;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn tags_parse_a_finder_binary_plist_with_colour_and_plain_tags() {
        let mut buf = Vec::new();
        buf.extend_from_slice(b"bplist00");
        let arr_off = buf.len() as u8;
        buf.push(0xA2);
        buf.push(1);
        buf.push(2);
        let s1_off = buf.len() as u8;
        buf.push(0x55);
        buf.extend_from_slice(b"Red\n6");
        let s2_off = buf.len() as u8;
        buf.push(0x57);
        buf.extend_from_slice(b"invoice");
        let table_off = buf.len() as u64;
        buf.push(arr_off);
        buf.push(s1_off);
        buf.push(s2_off);
        buf.extend_from_slice(&[0u8; 6]);
        buf.push(1);
        buf.push(1);
        buf.extend_from_slice(&3u64.to_be_bytes());
        buf.extend_from_slice(&0u64.to_be_bytes());
        buf.extend_from_slice(&table_off.to_be_bytes());

        let mut raw = RawTags::default();
        parse(&buf, &mut raw);
        assert_eq!(2, raw.n);
        assert_eq!(b"red", raw.name(0));
        assert_eq!(b"invoice", raw.name(1));
    }

    #[test]
    fn tags_parse_an_xml_plist() {
        let xml = b"<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
                    <plist version=\"1.0\"><array>\n\
                    <string>Blue\n4</string><string>Taxes</string></array></plist>";
        let mut raw = RawTags::default();
        parse(xml, &mut raw);
        assert_eq!(2, raw.n);
        assert_eq!(b"blue", raw.name(0));
        assert_eq!(b"taxes", raw.name(1));
    }

    #[test]
    fn tags_malformed_input_yields_no_tags_instead_of_reading_out_of_bounds() {
        let mut raw = RawTags::default();
        parse(b"bplist00", &mut raw);
        assert!(raw.is_empty());
        let mut zeros = b"bplist00".to_vec();
        zeros.extend_from_slice(&[0u8; 40]);
        parse(&zeros, &mut raw);
        assert!(raw.is_empty());
        let mut truncated = RawTags::default();
        parse(b"bplist00\xA2\x01\x02", &mut truncated);
        assert!(truncated.is_empty());
    }

    #[test]
    fn tags_duplicates_collapse_and_over_long_names_are_dropped() {
        let mut raw = RawTags::default();
        raw.push(b"Work");
        raw.push(b"work");
        raw.push(b"WORK");
        assert_eq!(1, raw.n);
        let long = vec![b'x'; MAX_TAG_NAME_LEN + 1];
        raw.push(&long);
        assert_eq!(1, raw.n);
    }

    #[test]
    fn tags_table_interning_and_lookup() {
        let mut t = Table::new();
        let mut raw = RawTags::default();
        raw.push(b"Red\n6");
        raw.push(b"invoice");
        t.put(42, &raw);

        let red = t.id_of(b"red");
        let inv = t.id_of(b"invoice");
        assert!(red != 0 && inv != 0);
        assert_ne!(red, inv);
        assert!(t.has_tag(42, red));
        assert!(t.has_tag(42, inv));
        assert!(!t.has_tag(43, red));
        assert_eq!(0, t.id_of(b"green"));
        assert_eq!(1, t.tagged_count());

        let mut raw2 = RawTags::default();
        raw2.push(b"Red");
        t.put(43, &raw2);
        assert_eq!(red, t.id_of(b"red"));
        assert!(t.has_tag(43, red));

        let empty = RawTags::default();
        t.put(42, &empty);
        assert!(!t.has_tag(42, red));
        assert_eq!(1, t.tagged_count());
    }

    #[test]
    fn tags_reading_a_path_with_no_tags_is_empty_and_never_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let file_path = tmp.path().join("plain.txt");
        fs::write(&file_path, b"").unwrap();
        let raw = read(file_path.to_string_lossy().as_bytes());
        assert!(raw.is_empty());
        assert!(read(b"/nonexistent/whatever").is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_user_xdg_tags_round_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let file_path = tmp.path().join("tagged.txt");
        fs::write(&file_path, b"x").unwrap();
        let path = file_path.to_str().unwrap().as_bytes();
        match write(path, &["Red", " invoice ", "", "red", "Taxes"]) {
            Err(err) if err.raw_os_error() == Some(libc::EOPNOTSUPP) => return,
            Err(err) => panic!("setxattr: {err}"),
            Ok(()) => {}
        }
        let raw = read(path);
        assert_eq!(raw.n, 3);
        assert_eq!(b"red", raw.name(0));
        assert_eq!(b"invoice", raw.name(1));
        assert_eq!(b"taxes", raw.name(2));
    }
}
