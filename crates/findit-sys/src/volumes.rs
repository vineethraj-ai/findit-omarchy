//! Removable & offline volumes (`engine/src/volumes.zig`).
//!
//! Probes mount points and volume UUIDs on Darwin (`stat`, `statfs`,
//! `getattrlist ATTR_VOL_UUID`), persists `volumes.json` atomically, and
//! exports/imports per-volume v5 snapshots (`volumes/<id>.fndt`).

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use findit_core::ignore::strip_slash;
use findit_core::index::{Index, Kind};
use findit_core::score::path_basename;
use findit_core::snapshot;
use serde::{Deserialize, Serialize};

use crate::mmap;
use crate::tags::{self, RawTags};

pub const FILE_NAME: &str = "volumes.json";
pub const DIR_NAME: &str = "volumes";
pub const POLL_MS: u64 = 2000;
pub const MAX_VOLUMES: usize = 64;
pub const FLAG_OFFLINE: u32 = 1 << 4;

/// Test knob: treat every root as a removable volume (`volumes.zig:force_non_boot`).
pub static FORCE_NON_BOOT: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Volume {
    pub volume_id: u32,
    pub dev: i32,
    pub name: Vec<u8>,
    pub root: Vec<u8>,
    pub uuid: [u8; 16],
    pub mounted: bool,
    pub file_count: u32,
    pub last_seen_ms: u64,
}

impl Volume {
    #[inline]
    pub fn has_uuid(&self) -> bool {
        self.uuid.iter().any(|&b| b != 0)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VolumeJson {
    pub volume_id: u32,
    pub name: String,
    pub mounted: bool,
    pub root: String,
    pub file_count: u32,
    pub last_seen_ms: u64,
    #[serde(default)]
    pub dev: i32,
    #[serde(default)]
    pub uuid: String,
}

pub struct Table {
    pub items: Vec<Volume>,
    pub offline_count: AtomicU32,
    pub boot_dev: i32,
    pub keep: bool,
    pub last_poll_ms: u64,
    pub dirty: bool,
}

impl Table {
    pub fn init(keep: bool) -> Self {
        Self {
            items: Vec::new(),
            offline_count: AtomicU32::new(0),
            boot_dev: dev_of(b"/"),
            keep,
            last_poll_ms: 0,
            dirty: false,
        }
    }

    pub fn find(&self, root: &[u8]) -> Option<usize> {
        let r = strip_slash(root);
        self.items.iter().position(|v| v.root == r)
    }

    pub fn find_id(&self, id: u32) -> Option<usize> {
        self.items.iter().position(|v| v.volume_id == id)
    }

    pub fn recount(&self) {
        let n = self.items.iter().filter(|v| !v.mounted).count() as u32;
        self.offline_count.store(n, Ordering::Release);
    }

    pub fn to_json_rows(&mut self, idx: &Index) -> Vec<VolumeJson> {
        let mut rows = Vec::with_capacity(self.items.len());
        for v in &mut self.items {
            if v.mounted {
                v.file_count = count_under(idx, &v.root);
            }
            rows.push(VolumeJson {
                volume_id: v.volume_id,
                name: String::from_utf8_lossy(&v.name).into_owned(),
                mounted: v.mounted,
                root: String::from_utf8_lossy(&v.root).into_owned(),
                file_count: v.file_count,
                last_seen_ms: v.last_seen_ms,
                dev: v.dev,
                uuid: if v.has_uuid() {
                    uuid_string(&v.uuid)
                } else {
                    String::new()
                },
            });
        }
        rows
    }

    pub fn to_json(&mut self, idx: &Index) -> String {
        let rows = self.to_json_rows(idx);
        serde_json::to_string(&rows).unwrap_or_else(|_| "[]".to_string())
    }

    /// Loads `volumes.json` from `index_dir`.
    pub fn load(&mut self, index_dir: &Path, configured_roots: &[&[u8]]) {
        let path = index_dir.join(FILE_NAME);
        let Ok(data) = fs::read_to_string(&path) else {
            return;
        };
        let Ok(parsed) = serde_json::from_str::<Vec<VolumeJson>>(&data) else {
            return;
        };
        for row in parsed {
            let root_bytes = strip_slash(row.root.as_bytes());
            if self.find(root_bytes).is_some() {
                continue;
            }
            let configured = configured_roots
                .iter()
                .any(|&r| strip_slash(r) == root_bytes);
            if !configured {
                continue;
            }
            if self.items.len() >= MAX_VOLUMES {
                break;
            }
            self.items.push(Volume {
                volume_id: row.volume_id,
                dev: row.dev,
                name: row.name.into_bytes(),
                root: root_bytes.to_vec(),
                uuid: parse_uuid(&row.uuid),
                mounted: false,
                file_count: row.file_count,
                last_seen_ms: row.last_seen_ms,
            });
        }
        self.recount();
    }

    pub fn save_if_dirty(&mut self, index_dir: &Path, idx: &Index) -> io::Result<()> {
        if !self.dirty {
            return Ok(());
        }
        let js = self.to_json(idx);
        self.dirty = false;
        if let Err(e) = save_json(index_dir, js.as_bytes()) {
            self.dirty = true;
            return Err(e);
        }
        Ok(())
    }
}

#[inline]
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Debug, Clone)]
pub struct Probe {
    pub dev: i32,
    pub name: Vec<u8>,
    pub uuid: [u8; 16],
}

#[cfg(unix)]
pub fn dev_of(path: &[u8]) -> i32 {
    use std::os::unix::fs::MetadataExt;
    let Ok(s) = std::str::from_utf8(path) else {
        return 0;
    };
    let Ok(meta) = fs::metadata(s) else {
        return 0;
    };
    meta.dev() as i32
}

#[cfg(not(unix))]
pub fn dev_of(_path: &[u8]) -> i32 {
    0
}

/// One row of `/proc/self/mountinfo`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinuxMount {
    pub id: u32,
    pub major: u32,
    pub minor: u32,
    /// Filesystem-relative root (the fourth mountinfo field).
    pub root: String,
    pub mount_point: String,
    pub fs_type: String,
    pub source: String,
}

const VIRTUAL_FSTYPES: &[&str] = &[
    "proc",
    "sysfs",
    "tmpfs",
    "devtmpfs",
    "devpts",
    "cgroup",
    "cgroup2",
    "overlay",
    "squashfs",
    "tracefs",
    "debugfs",
    "securityfs",
    "pstore",
    "efivarfs",
    "bpf",
    "autofs",
    "mqueue",
    "hugetlbfs",
    "ramfs",
    "fusectl",
    "configfs",
    "fuse.portal",
    "fuse.gvfsd-fuse",
    "nsfs",
];

fn is_virtual_fstype(fs: &str) -> bool {
    VIRTUAL_FSTYPES.contains(&fs)
}

/// Parses `/proc/self/mountinfo` text. Escapes `\040`, `\011`, `\012`, and `\134`
/// (and any other 3-digit octal) are unescaped. Malformed lines are skipped.
pub fn parse_mountinfo(text: &str) -> Vec<LinuxMount> {
    let mut out = Vec::new();
    for line in text.lines() {
        if line.is_empty() {
            continue;
        }
        let fields: Vec<&str> = line.split(' ').filter(|field| !field.is_empty()).collect();
        let Some(sep) = fields.iter().position(|field| *field == "-") else {
            continue;
        };
        if sep < 5 || fields.len() < sep + 3 {
            continue;
        }
        let Ok(id) = fields[0].parse::<u32>() else {
            continue;
        };
        let Some((major, minor)) = fields[2].split_once(':') else {
            continue;
        };
        let (Ok(major), Ok(minor)) = (major.parse::<u32>(), minor.parse::<u32>()) else {
            continue;
        };
        out.push(LinuxMount {
            id,
            major,
            minor,
            root: unescape_mount(fields[3]),
            mount_point: unescape_mount(fields[4]),
            fs_type: unescape_mount(fields[sep + 1]),
            source: unescape_mount(fields[sep + 2]),
        });
    }
    out
}

/// Real filesystems from a mountinfo document. Pseudo and virtual fstypes are dropped.
pub fn discovered_volumes(text: &str) -> Vec<LinuxMount> {
    parse_mountinfo(text)
        .into_iter()
        .filter(|mount| !is_virtual_fstype(&mount.fs_type))
        .collect()
}

fn unescape_mount(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() {
            let oct = &text[i + 1..i + 4];
            if oct.bytes().all(|b| b.is_ascii_digit())
                && let Ok(value) = u8::from_str_radix(oct, 8)
            {
                out.push(char::from(value));
                i += 4;
                continue;
            }
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
pub fn probe(path: &[u8]) -> Option<Probe> {
    use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_ushort, c_void};
    use std::os::unix::fs::MetadataExt;

    const ATTR_BIT_MAP_COUNT: c_ushort = 5;
    const ATTR_VOL_INFO: u32 = 0x8000_0000;
    const ATTR_VOL_UUID: u32 = 0x0004_0000;

    #[repr(C)]
    struct AttrList {
        bitmapcount: c_ushort,
        reserved: u16,
        commonattr: u32,
        volattr: u32,
        dirattr: u32,
        fileattr: u32,
        forkattr: u32,
    }

    #[repr(C)]
    struct VolUuidOut {
        len: u32,
        uuid: [u8; 16],
    }

    // SAFETY: Standard Darwin `getattrlist` declaration.
    unsafe extern "C" {
        fn getattrlist(
            path: *const c_char,
            attrlist: *mut c_void,
            attrbuf: *mut c_void,
            attrbufsize: usize,
            options: c_uint,
        ) -> c_int;
    }

    if path.is_empty() || path.len() >= 1024 {
        return None;
    }
    let s = std::str::from_utf8(path).ok()?;
    let meta = fs::metadata(s).ok()?;
    let dev = meta.dev() as i32;
    let c_path = CString::new(path).ok()?;
    // SAFETY: `libc::statfs` is a C POD struct; zero-init is a valid starting state.
    let mut statfs_buf: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c_path` is a valid C string and `statfs_buf` is a valid `libc::statfs` struct.
    let rc = unsafe { libc::statfs(c_path.as_ptr(), &mut statfs_buf) };
    if rc != 0 {
        let base = path_basename(strip_slash(path));
        return Some(Probe {
            dev,
            name: if base.is_empty() {
                b"/".to_vec()
            } else {
                base.to_vec()
            },
            uuid: [0u8; 16],
        });
    }

    // SAFETY: `f_mntonname` in a successful `statfs` result is NUL-terminated.
    let mnt_bytes = unsafe { CStr::from_ptr(statfs_buf.f_mntonname.as_ptr()).to_bytes() };
    let name = if FORCE_NON_BOOT.load(Ordering::Acquire) {
        path_basename(strip_slash(path)).to_vec()
    } else if mnt_bytes.len() <= 1 {
        b"/".to_vec()
    } else {
        path_basename(strip_slash(mnt_bytes)).to_vec()
    };

    let mut al = AttrList {
        bitmapcount: ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: 0,
        volattr: ATTR_VOL_INFO | ATTR_VOL_UUID,
        dirattr: 0,
        fileattr: 0,
        forkattr: 0,
    };
    let mut out = VolUuidOut {
        len: 0,
        uuid: [0u8; 16],
    };
    let out_size = std::mem::size_of::<VolUuidOut>();
    // SAFETY: `f_mntonname` is NUL-terminated and `al`/`out` are valid `#[repr(C)]` structs.
    let attr_rc = unsafe {
        getattrlist(
            statfs_buf.f_mntonname.as_ptr(),
            &mut al as *mut AttrList as *mut c_void,
            &mut out as *mut VolUuidOut as *mut c_void,
            out_size,
            0,
        )
    };
    let uuid = if attr_rc == 0 && (out.len as usize) >= out_size {
        out.uuid
    } else {
        [0u8; 16]
    };

    Some(Probe { dev, name, uuid })
}

#[cfg(target_os = "linux")]
pub fn probe(path: &[u8]) -> Option<Probe> {
    let text = std::str::from_utf8(path).ok()?;
    if fs::metadata(text).is_err() {
        return None;
    }
    let dev = dev_of(path);
    let mounts = fs::read_to_string("/proc/self/mountinfo")
        .ok()
        .map(|body| parse_mountinfo(&body))
        .unwrap_or_default();
    let found = longest_mount(&mounts, text);
    let virtual_fs = found
        .as_ref()
        .is_none_or(|mount| is_virtual_fstype(&mount.fs_type));
    let name = if virtual_fs {
        virtual_name(path)
    } else {
        mount_name(found.as_ref().unwrap())
    };
    let uuid = match found {
        Some(mount) if !is_virtual_fstype(&mount.fs_type) => mount_uuid(mount),
        Some(mount) => xxh_uuid(mount),
        None => [0u8; 16],
    };
    Some(Probe { dev, name, uuid })
}

#[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "linux")))]
pub fn probe(path: &[u8]) -> Option<Probe> {
    let s = std::str::from_utf8(path).ok()?;
    if fs::metadata(s).is_err() {
        return None;
    }
    let dev = dev_of(path);
    let base = path_basename(strip_slash(path));
    Some(Probe {
        dev,
        name: if base.is_empty() {
            b"/".to_vec()
        } else {
            base.to_vec()
        },
        uuid: [0u8; 16],
    })
}

#[cfg(target_os = "linux")]
fn virtual_name(path: &[u8]) -> Vec<u8> {
    if strip_slash(path) == b"/" {
        return b"Root".to_vec();
    }
    let base = path_basename(strip_slash(path));
    if base.is_empty() {
        b"Root".to_vec()
    } else {
        base.to_vec()
    }
}

#[cfg(target_os = "linux")]
fn mount_name(mount: &LinuxMount) -> Vec<u8> {
    if mount.mount_point == "/" {
        return b"Root".to_vec();
    }
    let base = path_basename(mount.mount_point.as_bytes());
    if base.is_empty() {
        b"Root".to_vec()
    } else {
        base.to_vec()
    }
}

#[cfg(target_os = "linux")]
fn longest_mount<'a>(mounts: &'a [LinuxMount], path: &str) -> Option<&'a LinuxMount> {
    let path = path.trim_end_matches('/');
    let path = if path.is_empty() { "/" } else { path };
    mounts
        .iter()
        .filter(|mount| under_mount(path, &mount.mount_point))
        .max_by_key(|mount| mount.mount_point.len())
}

#[cfg(target_os = "linux")]
fn under_mount(path: &str, mount: &str) -> bool {
    if mount == "/" {
        path.starts_with('/')
    } else {
        path == mount
            || path
                .strip_prefix(mount)
                .is_some_and(|rest| rest.starts_with('/'))
    }
}

#[cfg(target_os = "linux")]
fn mount_uuid(mount: &LinuxMount) -> [u8; 16] {
    uuid_from_by_uuid(mount).unwrap_or_else(|| xxh_uuid(mount))
}

#[cfg(target_os = "linux")]
fn xxh_uuid(mount: &LinuxMount) -> [u8; 16] {
    let identity = format!(
        "{}:{}:{}:{}:{}",
        mount.major, mount.minor, mount.fs_type, mount.source, mount.mount_point
    );
    let mut uuid = [0u8; 16];
    let high = xxhash_rust::xxh64::xxh64(identity.as_bytes(), 0);
    let low = xxhash_rust::xxh64::xxh64(identity.as_bytes(), 0x4649_4e44);
    uuid[..8].copy_from_slice(&high.to_le_bytes());
    uuid[8..].copy_from_slice(&low.to_le_bytes());
    uuid
}

#[cfg(target_os = "linux")]
fn uuid_from_by_uuid(mount: &LinuxMount) -> Option<[u8; 16]> {
    if let Some(name) = mount.source.strip_prefix("UUID=") {
        let uuid = parse_uuid(name);
        if uuid != [0; 16] {
            return Some(uuid);
        }
    }
    if mount.source.contains("by-uuid") {
        let uuid = parse_uuid(
            Path::new(&mount.source)
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .as_ref(),
        );
        if uuid != [0; 16] {
            return Some(uuid);
        }
    }
    let source = Path::new(&mount.source);
    let source = source
        .is_absolute()
        .then(|| fs::canonicalize(source).ok())??;
    let entries = fs::read_dir("/dev/disk/by-uuid").ok()?;
    for entry in entries.flatten() {
        let target = fs::canonicalize(entry.path()).ok();
        let path_match = target.as_ref() == Some(&source);
        let id_match = target
            .as_ref()
            .and_then(|path| device_ids(path))
            .is_some_and(|(major, minor)| major == mount.major && minor == mount.minor);
        if !path_match && !id_match {
            continue;
        }
        let uuid = parse_uuid(&entry.file_name().to_string_lossy());
        if uuid != [0; 16] {
            return Some(uuid);
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn device_ids(path: &Path) -> Option<(u32, u32)> {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::metadata(path).ok()?;
    let dev = meta.rdev() as libc::dev_t;
    Some((libc::major(dev) as u32, libc::minor(dev) as u32))
}

pub fn uuid_string(u: &[u8; 16]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut buf = Vec::with_capacity(36);
    for (i, &b) in u.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            buf.push(b'-');
        }
        buf.push(HEX[(b >> 4) as usize]);
        buf.push(HEX[(b & 0x0f) as usize]);
    }
    String::from_utf8(buf).unwrap()
}

pub fn parse_uuid(s: &str) -> [u8; 16] {
    let mut out = [0u8; 16];
    let mut n = 0usize;
    let mut hi: Option<u8> = None;
    for ch in s.bytes() {
        if ch == b'-' {
            continue;
        }
        let v = match ch {
            b'0'..=b'9' => ch - b'0',
            b'a'..=b'f' => ch - b'a' + 10,
            b'A'..=b'F' => ch - b'A' + 10,
            _ => return [0u8; 16],
        };
        if let Some(h) = hi {
            if n >= 16 {
                break;
            }
            out[n] = (h << 4) | v;
            n += 1;
            hi = None;
        } else {
            hi = Some(v);
        }
    }
    out
}

pub fn count_under(idx: &Index, root: &[u8]) -> u32 {
    let Some(root_id) = idx.lookup_path(root) else {
        return 0;
    };
    let mut n = 0u32;
    let total = idx.count();
    for id in (root_id + 1)..=total {
        let Some(r) = idx.get(id) else {
            continue;
        };
        if r.kind != Kind::File && r.kind != Kind::Package {
            continue;
        }
        if idx.is_descendant(id, root_id) {
            n += 1;
        }
    }
    n
}

pub fn is_under_any(idx: &Index, id: u32, roots: &[u32]) -> bool {
    if roots.is_empty() {
        return false;
    }
    let mut cur = id;
    let mut depth = 0u32;
    while cur != 0 && depth < 512 {
        if roots.contains(&cur) {
            return true;
        }
        let Some(r) = idx.get_raw(cur) else {
            return false;
        };
        cur = r.parent_id;
        depth += 1;
    }
    false
}

pub fn save_json(dir: &Path, js: &[u8]) -> io::Result<()> {
    save_json_with_writer(dir, js, |f, data| f.write_all(data))
}

pub fn save_json_with_writer<F>(dir: &Path, js: &[u8], write_fn: F) -> io::Result<()>
where
    F: FnOnce(&mut File, &[u8]) -> io::Result<()>,
{
    let tmp_path = dir.join(format!("{FILE_NAME}.tmp"));
    let final_path = dir.join(FILE_NAME);
    let res = (|| {
        let mut f = File::create(&tmp_path)?;
        write_fn(&mut f, js)?;
        findit_core::snapshot::fsync(&f)?;
        Ok(())
    })();
    if let Err(e) = res {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }
    if let Err(e) = fs::rename(&tmp_path, &final_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Per-volume snapshot export / import (`volumes/<volume_id>.fndt`)

fn copy_tags(dst: &mut tags::Table, new_id: u32, src: &tags::Table, old_id: u32) {
    let Some(set) = src.get(old_id) else {
        return;
    };
    let mut raw = RawTags::default();
    for &tag_id in set.slice() {
        if tag_id > 0 && (tag_id as usize) <= src.names.len() {
            raw.push(&src.names[(tag_id - 1) as usize]);
        }
    }
    dst.put(new_id, &raw);
}

pub fn copy_subtree(
    dst: &mut Index,
    src: &Index,
    root_id: u32,
    dst_tags: &mut tags::Table,
    src_tags: &tags::Table,
) {
    let mut map: HashMap<u32, u32> = HashMap::new();
    let total = src.count();
    for id in root_id..=total {
        let Some(r) = src.get(id) else {
            continue;
        };
        let new_parent = if id == root_id {
            0
        } else {
            let Some(&p) = map.get(&r.parent_id) else {
                continue;
            };
            p
        };
        let nm = src.name(&r).to_vec();
        let new_id = dst.add_record_full(
            new_parent, &nm, r.kind, r.flags, r.size, r.mtime_ns, r.inode, 0,
        );
        map.insert(id, new_id);
        copy_tags(dst_tags, new_id, src_tags, id);
        dst.clear_scratch();
        let own_nm = if new_parent == 0 {
            path_basename(strip_slash(&nm))
        } else {
            &nm
        };
        dst.emit_own_keys(own_nm);
        if new_parent != 0 {
            dst.emit_ancestor_token_keys(new_parent);
        }
        dst.flush_scratch(new_id);
    }
}

/// Exports `<index_dir>/volumes/<volume_id>.fndt` for one volume.
pub fn export_volume_snapshot(
    index_dir: &Path,
    volume_id: u32,
    volumes: &[Volume],
    src_idx: &Index,
    src_tags: &tags::Table,
    snapshot_gen: u64,
) -> io::Result<bool> {
    let mut sub = Index::new();
    let mut sub_tags = tags::Table::new();
    let mut any = false;
    for v in volumes {
        if v.volume_id != volume_id || !v.mounted {
            continue;
        }
        let Some(root_id) = src_idx.lookup_path(&v.root) else {
            continue;
        };
        copy_subtree(&mut sub, src_idx, root_id, &mut sub_tags, src_tags);
        any = true;
    }
    if !any {
        return Ok(false);
    }
    let tag_bytes = sub_tags.serialize(&sub);
    let buf = snapshot::build(&sub, snapshot_gen, b"", b"", &tag_bytes);
    let vol_dir = index_dir.join(DIR_NAME);
    fs::create_dir_all(&vol_dir)?;
    let final_path = vol_dir.join(format!("{volume_id}.fndt"));
    let tmp_path = vol_dir.join(findit_core::snapshot::unique_tmp_name(&format!(
        "{volume_id}.fndt"
    )));
    let written = (|| {
        let mut f = File::create(&tmp_path)?;
        f.write_all(&buf)?;
        findit_core::snapshot::fsync(&f)?;
        fs::rename(&tmp_path, &final_path)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    written?;
    Ok(true)
}

/// Imports `<index_dir>/volumes/<volume_id>.fndt` into `dst_idx` and `dst_tags`
/// for offline roots of `volume_id`. Returns the number of imported records.
pub fn import_volume_snapshot(
    index_dir: &Path,
    volume_id: u32,
    volumes: &[Volume],
    dst_idx: &mut Index,
    dst_tags: &mut tags::Table,
    index_tags: bool,
) -> Result<u32, snapshot::SnapshotError> {
    let path = index_dir.join(DIR_NAME).join(format!("{volume_id}.fndt"));
    let view = match mmap::map_verified(&path) {
        Ok(v) => v,
        Err(snapshot::SnapshotError::NotFound) => return Ok(0),
        Err(e) => return Err(e),
    };
    if view.count() == 0 {
        return Ok(0);
    }
    let mut retained_index = Index::new();
    retained_index.publish_snapshot(view.clone());
    let mut retained_tags = tags::Table::new();
    if index_tags {
        retained_tags
            .load(view.tags(), &retained_index)
            .map_err(|_| snapshot::SnapshotError::CorruptSnapshot)?;
    }

    let mut map: HashMap<u32, u32> = HashMap::new();
    let mut imported = 0u32;
    let names = view.names();
    for id in 1..=view.count() {
        let Some(r) = view.record(id) else {
            continue;
        };
        if r.kind == Kind::Unknown {
            continue;
        }
        let nm = &names[r.name_off as usize..(r.name_off as usize) + (r.name_len as usize)];
        let new_parent = if r.parent_id != 0 {
            let Some(&p) = map.get(&r.parent_id) else {
                continue;
            };
            p
        } else {
            let wanted = volumes.iter().any(|v| {
                v.volume_id == volume_id && !v.mounted && v.root.as_slice() == strip_slash(nm)
            });
            if !wanted || dst_idx.lookup_path(nm).is_some() {
                continue;
            }
            0
        };
        let new_id = dst_idx.add_record_full(
            new_parent, nm, r.kind, r.flags, r.size, r.mtime_ns, r.inode, 0,
        );
        map.insert(id, new_id);
        copy_tags(dst_tags, new_id, &retained_tags, id);
        dst_idx.clear_scratch();
        let own_nm = if new_parent == 0 {
            path_basename(strip_slash(nm))
        } else {
            nm
        };
        dst_idx.emit_own_keys(own_nm);
        if new_parent != 0 {
            dst_idx.emit_ancestor_token_keys(new_parent);
        }
        dst_idx.flush_scratch(new_id);
        imported += 1;
    }
    Ok(imported)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuid_round_trip() {
        let u: [u8; 16] = [
            0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde, 0xf0, 0x01, 0x23, 0x45, 0x67, 0x89, 0xab,
            0xcd, 0xef,
        ];
        let s = uuid_string(&u);
        assert_eq!("12345678-9abc-def0-0123-456789abcdef", s);
        assert_eq!(u, parse_uuid(&s));
    }

    #[test]
    fn probe_boot_volume() {
        let p = probe(b"/").unwrap();
        assert_ne!(0, p.dev);
        assert_eq!(b"Root", p.name.as_slice());
    }

    #[test]
    fn parse_mountinfo_unescapes_spaces_and_drops_virtual_filesystems() {
        let text = r#"
21 1 0:21 / /proc rw,nosuid,nodev,noexec - proc proc rw
22 1 0:22 / /tmp rw,nosuid,nodev - tmpfs tmpfs rw
36 1 8:1 / / rw,relatime - ext4 /dev/sda1 rw
40 36 8:16 / /mnt/My\040Disk rw,relatime - btrfs /dev/sdb1 rw
"#;
        let all = parse_mountinfo(text);
        let disk = all
            .iter()
            .find(|mount| mount.mount_point == "/mnt/My Disk")
            .unwrap();
        assert_eq!(disk.fs_type, "btrfs");
        assert_eq!(disk.source, "/dev/sdb1");
        assert_eq!((disk.major, disk.minor), (8, 16));
        assert_eq!(disk.root, "/");
        let real = discovered_volumes(text);
        assert_eq!(real.len(), 2);
        assert!(
            real.iter()
                .any(|mount| mount.fs_type == "ext4" && mount.mount_point == "/")
        );
        assert!(real.iter().any(|mount| mount.fs_type == "btrfs"));
        assert!(
            real.iter()
                .all(|mount| mount.fs_type != "proc" && mount.fs_type != "tmpfs")
        );
    }

    #[test]
    fn probe_tempdir_is_some_on_any_filesystem() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().canonicalize().unwrap();
        let probe = probe(path.to_str().unwrap().as_bytes()).unwrap();
        assert_ne!(0, probe.dev);
        assert!(!probe.name.is_empty());
    }

    #[test]
    fn volumes_partial_write_failure_preserves_previous_json_and_removes_temp() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        fs::write(dir.join(FILE_NAME), b"good state").unwrap();

        let res = save_json_with_writer(dir, b"new state", |f, _| {
            f.write_all(b"partial")?;
            Err(io::Error::other("NoSpaceLeft"))
        });
        assert!(res.is_err());
        assert_eq!(
            b"good state",
            fs::read(dir.join(FILE_NAME)).unwrap().as_slice()
        );
        assert!(!dir.join(format!("{FILE_NAME}.tmp")).exists());

        save_json(dir, b"new state").unwrap();
        assert_eq!(
            b"new state",
            fs::read(dir.join(FILE_NAME)).unwrap().as_slice()
        );
    }
}
