//! Engine-bound half of `engine/src/volumes.zig`.
//!
//! Registered roots retain their records while offline when retention is on.
//! Identity changes always drop the previous subtree. The sys crate owns mount
//! probing, JSON rows and atomic writes, and retained snapshot serialization.
//! Functions ending in `_locked` and functions taking `Shared` require its lock.

use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::sync::atomic::Ordering;

use findit_core::ignore::strip_slash;
use findit_sys::volumes as sys;

use crate::engine::{Engine, Shared};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    NotVolume,
    Online,
    Offline,
}

pub fn refresh(e: &Engine, root: &[u8], from_walk: bool) -> State {
    refresh_locked(e, &mut e.shared.lock().unwrap(), root, from_walk)
}

pub fn refresh_locked(e: &Engine, sh: &mut Shared, root: &[u8], from_walk: bool) -> State {
    let root = strip_slash(root);
    let existing = sh.volumes.find(root);
    let Some(pr) = sys::probe(root) else {
        if let Some(i) = existing {
            if sh.volumes.items[i].mounted {
                go_offline(e, sh, i);
            }
            return State::Offline;
        }
        return State::NotVolume;
    };
    let is_volume = sys::FORCE_NON_BOOT.load(Ordering::Relaxed)
        || (pr.dev != sh.volumes.boot_dev && sh.volumes.boot_dev != 0);
    if !is_volume {
        if let Some(i) = existing {
            if sh.volumes.items[i].mounted {
                go_offline(e, sh, i);
            }
            return State::Offline;
        }
        return State::NotVolume;
    }
    if let Some(i) = existing {
        let v = &sh.volumes.items[i];
        let same_identity = if v.has_uuid() && pr.uuid.iter().any(|&b| b != 0) {
            v.uuid == pr.uuid
        } else {
            v.name == pr.name
        };
        if !same_identity {
            crate::log_warn!(
                "volumes: {} is now {}, was {}; forgetting old contents",
                String::from_utf8_lossy(root),
                String::from_utf8_lossy(&pr.name),
                String::from_utf8_lossy(&v.name)
            );
            drop_records(e, sh, i);
            let v = &mut sh.volumes.items[i];
            v.name = pr.name;
            v.uuid = pr.uuid;
            v.dev = pr.dev;
            v.volume_id = pr.dev as u32;
            v.mounted = false;
        }
        let v = &mut sh.volumes.items[i];
        let was_offline = !v.mounted;
        v.dev = pr.dev;
        v.uuid = pr.uuid;
        v.last_seen_ms = sys::now_ms();
        if was_offline {
            v.mounted = true;
            crate::log_info!(
                "volumes: {} ({}) is back online",
                String::from_utf8_lossy(&v.name),
                String::from_utf8_lossy(root)
            );
            sh.volumes.recount();
            sh.volumes.dirty = true;
            if !from_walk {
                if sh.index.lookup_path(root).is_some() {
                    e.enqueue_rescan(sh, root);
                } else {
                    sh.rescan_queue.push(crate::engine::Rescan::default());
                }
            }
        }
        return State::Online;
    }
    if sh.volumes.items.len() >= sys::MAX_VOLUMES {
        return State::NotVolume;
    }
    crate::log_info!(
        "volumes: registered {} at {} (dev {})",
        String::from_utf8_lossy(&pr.name),
        String::from_utf8_lossy(root),
        pr.dev
    );
    sh.volumes.items.push(sys::Volume {
        volume_id: pr.dev as u32,
        dev: pr.dev,
        name: pr.name,
        root: root.to_vec(),
        uuid: pr.uuid,
        mounted: true,
        file_count: 0,
        last_seen_ms: sys::now_ms(),
    });
    sh.volumes.dirty = true;
    State::Online
}

pub fn go_offline(e: &Engine, sh: &mut Shared, i: usize) {
    let v = &mut sh.volumes.items[i];
    v.file_count = sys::count_under(&sh.index, &v.root);
    v.mounted = false;
    v.last_seen_ms = sys::now_ms();
    crate::log_info!(
        "volumes: {} ({}) went offline; {} files {}",
        String::from_utf8_lossy(&v.name),
        String::from_utf8_lossy(&v.root),
        v.file_count,
        if sh.volumes.keep {
            "retained"
        } else {
            "dropped (keep_offline_volumes off)"
        }
    );
    sh.volumes.recount();
    sh.volumes.dirty = true;
    if !sh.volumes.keep {
        drop_records(e, sh, i);
        sh.volumes.items[i].file_count = 0;
    }
}

/// Tombstone the entire subtree, counting the operation once, as in Zig.
pub fn drop_records(e: &Engine, sh: &mut Shared, i: usize) {
    let Some(id) = sh.index.lookup_path(&sh.volumes.items[i].root) else {
        return;
    };
    sh.index.tombstone(id);
    sh.delta.stats.tombstones += 1;
    sh.delta.touch();
    e.record_count
        .store(sh.index.live_count(), Ordering::Release);
}

pub fn poll(e: &Engine) {
    let now = sys::now_ms();
    {
        let mut sh = e.shared.lock().unwrap();
        if now.saturating_sub(sh.volumes.last_poll_ms) < sys::POLL_MS {
            return;
        }
        sh.volumes.last_poll_ms = now;
    }
    poll_now(e);
}

pub fn poll_now(e: &Engine) {
    if e.stopping() {
        return;
    }
    let known: Vec<Vec<u8>> = {
        let sh = e.shared.lock().unwrap();
        sh.volumes
            .items
            .iter()
            .take(sys::MAX_VOLUMES)
            .map(|v| v.root.clone())
            .collect()
    };
    for root in &known {
        refresh(e, root, false);
    }
    for root in e.roots() {
        if !known.iter().any(|r| r.as_slice() == strip_slash(&root)) {
            refresh(e, &root, false);
        }
    }
    save_if_dirty(e);
}

pub fn note_root(e: &Engine, root: &[u8]) {
    refresh(e, root, true);
}

pub fn root_unavailable(e: &Engine, root: &[u8]) -> bool {
    refresh(e, root, true) == State::Offline
}

// Deliberately not ignore::under_root: Zig does not special-case root "/".
fn contains(root: &[u8], path: &[u8]) -> bool {
    path.starts_with(root) && (path.len() == root.len() || path[root.len()] == b'/')
}

pub fn is_offline_path(e: &Engine, path: &[u8]) -> bool {
    let root = {
        let sh = e.shared.lock().unwrap();
        sh.volumes
            .items
            .iter()
            .find(|v| contains(&v.root, strip_slash(path)))
            .map(|v| v.root.clone())
    };
    root.is_some_and(|r| refresh(e, &r, false) == State::Offline)
}

pub fn missing_path_is_offline_locked(e: &Engine, sh: &mut Shared, path: &[u8]) -> bool {
    let root = sh
        .volumes
        .items
        .iter()
        .find(|v| contains(&v.root, path))
        .map(|v| v.root.clone());
    root.is_some_and(|r| refresh_locked(e, sh, &r, false) == State::Offline)
}

pub fn is_under_offline_root(e: &Engine, path: &[u8]) -> bool {
    let sh = e.shared.lock().unwrap();
    sh.volumes
        .items
        .iter()
        .any(|v| !v.mounted && contains(&v.root, strip_slash(path)))
}

pub fn offline_root_ids(sh: &Shared) -> Vec<u32> {
    sh.volumes
        .items
        .iter()
        .filter(|v| !v.mounted)
        .filter_map(|v| sh.index.lookup_path(&v.root))
        .collect()
}

pub fn root_ids_named(sh: &Shared, name: &[u8]) -> Option<Vec<u32>> {
    let as_id = std::str::from_utf8(name)
        .ok()
        .and_then(|s| s.parse::<u32>().ok());
    let mut found = false;
    let mut ids = Vec::new();
    for v in &sh.volumes.items {
        if v.name.eq_ignore_ascii_case(name)
            || v.root == strip_slash(name)
            || as_id == Some(v.volume_id)
        {
            found = true;
            if let Some(id) = sh.index.lookup_path(&v.root) {
                ids.push(id);
            }
        }
    }
    found.then_some(ids)
}

pub fn offline_flag(sh: &Shared, id: u32) -> u32 {
    if offline_count(sh) == 0 {
        return 0;
    }
    let mut roots = [0; sys::MAX_VOLUMES];
    let mut n = 0;
    for v in &sh.volumes.items {
        if !v.mounted
            && let Some(root) = sh.index.lookup_path(&v.root)
            && n < roots.len()
        {
            roots[n] = root;
            n += 1;
        }
    }
    if sys::is_under_any(&sh.index, id, &roots[..n]) {
        sys::FLAG_OFFLINE
    } else {
        0
    }
}

pub fn offline_count(sh: &Shared) -> u32 {
    sh.volumes.offline_count.load(Ordering::Acquire)
}

pub fn prune_roots(_e: &Engine, sh: &mut Shared) {
    let old_len = sh.volumes.items.len();
    sh.volumes
        .items
        .retain(|v| sh.roots.iter().any(|r| strip_slash(r) == v.root));
    if sh.volumes.items.len() != old_len {
        sh.volumes.dirty = true;
    }
    sh.volumes.recount();
}

pub fn to_json(e: &Engine) -> String {
    let mut guard = e.shared.lock().unwrap();
    let sh = &mut *guard;
    sh.volumes.to_json(&sh.index)
}

#[allow(clippy::result_unit_err)]
/// `volumes.zig:forget` error set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotFound;

impl std::fmt::Display for NotFound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("volume not found")
    }
}

impl std::error::Error for NotFound {}

pub fn forget(e: &Engine, volume_id: u32) -> Result<(), NotFound> {
    {
        let mut sh = e.shared.lock().unwrap();
        sh.volumes.find_id(volume_id).ok_or(NotFound)?;
        let mut i = 0;
        while i < sh.volumes.items.len() {
            let v = &sh.volumes.items[i];
            if v.volume_id != volume_id || v.mounted {
                i += 1;
                continue;
            }
            drop_records(e, &mut sh, i);
            sh.volumes.items.remove(i);
        }
        sh.volumes.recount();
        sh.volumes.dirty = true;
    }
    if let Some(dir) = e.snapshot_dir() {
        let _ = std::fs::remove_file(dir.join(sys::DIR_NAME).join(format!("{volume_id}.fndt")));
    }
    save_if_dirty(e);
    Ok(())
}

pub fn load(e: &Engine, sh: &mut Shared) {
    let Some(dir) = e.snapshot_dir() else { return };
    let Ok(file) = std::fs::File::open(dir.join(sys::FILE_NAME)) else {
        return;
    };
    let mut data = Vec::new();
    if file.take((1 << 20) + 1).read_to_end(&mut data).is_err() || data.len() > 1 << 20 {
        return;
    }
    let rows = match serde_json::from_slice::<Vec<sys::VolumeJson>>(&data) {
        Ok(rows) => rows,
        Err(err) => {
            crate::log_warn!("volumes.json unreadable: {err}");
            return;
        }
    };
    for row in rows {
        let root = strip_slash(row.root.as_bytes());
        if sh.volumes.find(root).is_some() || !sh.roots.iter().any(|r| strip_slash(r) == root) {
            continue;
        }
        if sh.volumes.items.len() >= sys::MAX_VOLUMES {
            break;
        }
        sh.volumes.items.push(sys::Volume {
            volume_id: row.volume_id,
            dev: row.dev,
            name: row.name.into_bytes(),
            root: root.to_vec(),
            uuid: sys::parse_uuid(&row.uuid),
            mounted: false,
            file_count: row.file_count,
            last_seen_ms: row.last_seen_ms,
        });
    }
    sh.volumes.recount();
}

/// M2-104 bug 3: the read-only engine has no watcher or poller, so without
/// this every file of an ejected volume was a normal hit. Probe each root
/// once at open: a registered volume whose root is absent, on the boot
/// volume, or a different volume (name/UUID) is offline; so is any other
/// root whose directory no longer exists. Offline records are then hidden
/// from ordinary searches, carry `FLAG_OFFLINE`, and match `is:offline`,
/// exactly as in the writer engine. Nothing is dropped or written.
pub fn mark_read_only(e: &Engine) {
    let mut guard = e.shared.lock().unwrap();
    let sh = &mut *guard;
    load(e, sh);
    let force = sys::FORCE_NON_BOOT.load(Ordering::Relaxed);
    let boot = sh.volumes.boot_dev;
    for v in &mut sh.volumes.items {
        v.mounted = sys::probe(&v.root).is_some_and(|pr| {
            let same = if v.has_uuid() && pr.uuid.iter().any(|&b| b != 0) {
                v.uuid == pr.uuid
            } else {
                v.name == pr.name
            };
            same && (force || (pr.dev != boot && boot != 0))
        });
    }
    let missing: Vec<Vec<u8>> = sh
        .roots
        .iter()
        .map(|r| strip_slash(r).to_vec())
        .filter(|r| {
            sh.volumes.find(r).is_none()
                && !std::path::Path::new(std::ffi::OsStr::from_bytes(r)).exists()
        })
        .collect();
    for root in missing {
        if sh.volumes.items.len() >= sys::MAX_VOLUMES {
            break;
        }
        let name = root.rsplit(|&b| b == b'/').next().unwrap_or(&root).to_vec();
        let file_count = sys::count_under(&sh.index, &root);
        let volume_id = u32::MAX - sh.volumes.items.len() as u32;
        sh.volumes.items.push(sys::Volume {
            volume_id,
            dev: 0,
            name,
            root,
            uuid: [0; 16],
            mounted: false,
            file_count,
            last_seen_ms: 0,
        });
    }
    sh.volumes.recount();
    sh.volumes.dirty = false;
}

/// `(name, root, indexed files)` of every offline volume or missing root.
pub fn offline_list(e: &Engine) -> Vec<(Vec<u8>, Vec<u8>, u32)> {
    let sh = e.shared.lock().unwrap();
    sh.volumes
        .items
        .iter()
        .filter(|v| !v.mounted)
        .map(|v| {
            let n = if v.file_count != 0 {
                v.file_count
            } else {
                sys::count_under(&sh.index, &v.root)
            };
            (v.name.clone(), v.root.clone(), n)
        })
        .collect()
}

pub fn save_if_dirty(e: &Engine) {
    let Some(dir) = e.snapshot_dir() else {
        e.shared.lock().unwrap().volumes.dirty = false;
        return;
    };
    let json = {
        let mut guard = e.shared.lock().unwrap();
        let sh = &mut *guard;
        if !sh.volumes.dirty {
            return;
        }
        let json = sh.volumes.to_json(&sh.index);
        sh.volumes.dirty = false;
        json
    };
    if sys::save_json(&dir, json.as_bytes()).is_err() {
        e.shared.lock().unwrap().volumes.dirty = true;
    }
}

fn distinct_ids(sh: &Shared, mounted: bool) -> Vec<u32> {
    let mut ids = Vec::new();
    for v in &sh.volumes.items {
        if v.mounted == mounted && ids.len() < sys::MAX_VOLUMES && !ids.contains(&v.volume_id) {
            ids.push(v.volume_id);
        }
    }
    ids
}

pub fn export_all(e: &Engine) {
    if !e.shared.lock().unwrap().volumes.keep {
        return;
    }
    let Some(dir) = e.snapshot_dir() else { return };
    if std::fs::create_dir_all(dir.join(sys::DIR_NAME)).is_err() {
        return;
    }
    let ids = distinct_ids(&e.shared.lock().unwrap(), true);
    for id in ids {
        let sh = e.shared.lock().unwrap();
        if let Err(err) = sys::export_volume_snapshot(
            &dir,
            id,
            &sh.volumes.items,
            &sh.index,
            &sh.tags,
            e.gens.current_gen(),
        ) {
            crate::log_warn!("volumes: export {id} failed: {err}");
        }
    }
}

pub fn import_missing(e: &Engine) {
    if !e.shared.lock().unwrap().volumes.keep {
        return;
    }
    let Some(dir) = e.snapshot_dir() else { return };
    let ids = distinct_ids(&e.shared.lock().unwrap(), false);
    let index_tags = e.config.lock().unwrap().index_tags;
    for id in ids {
        let mut guard = e.shared.lock().unwrap();
        let sh = &mut *guard;
        match sys::import_volume_snapshot(
            &dir,
            id,
            &sh.volumes.items,
            &mut sh.index,
            &mut sh.tags,
            index_tags,
        ) {
            Ok(0) => {}
            Ok(imported) => {
                sh.delta.stats.inserts += imported;
                sh.delta.touch();
                sh.delta.stats.ops_since_compact += imported - 1;
                e.record_count
                    .store(sh.index.live_count(), Ordering::Release);
                crate::log_info!("volumes: re-imported {imported} records of offline volume {id}");
            }
            Err(err) => crate::log_warn!("volumes: import {id} failed: {err:?}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn uuid_round_trip() {
        let uuid = [
            0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde, 0xf0, 0x01, 0x23, 0x45, 0x67, 0x89, 0xab,
            0xcd, 0xef,
        ];
        let text = sys::uuid_string(&uuid);
        assert_eq!(text, "12345678-9abc-def0-0123-456789abcdef");
        assert_eq!(sys::parse_uuid(&text), uuid);
    }

    #[test]
    fn probe_boot_volume() {
        let probe = sys::probe(b"/").unwrap();
        assert_ne!(probe.dev, 0);
        assert_eq!(probe.name, b"Root");
    }

    #[test]
    fn volumes_partial_write_failure_preserves_previous_json_and_removes_temp() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        std::fs::write(dir.join(sys::FILE_NAME), b"good state").unwrap();
        let result = sys::save_json_with_writer(dir, b"new state", |file, _| {
            file.write_all(b"partial")?;
            Err(std::io::Error::other("NoSpaceLeft"))
        });
        assert!(result.is_err());
        assert_eq!(
            std::fs::read(dir.join(sys::FILE_NAME)).unwrap(),
            b"good state"
        );
        assert!(!dir.join(format!("{}.tmp", sys::FILE_NAME)).exists());
        sys::save_json(dir, b"new state").unwrap();
        assert_eq!(
            std::fs::read(dir.join(sys::FILE_NAME)).unwrap(),
            b"new state"
        );
    }
}
