//! Live FSEvents application: resolve filesystem metadata outside shared, then
//! apply complete events under shared. Rename pairs remain indivisible.

use std::collections::HashMap;
use std::os::unix::ffi::OsStrExt;
use std::sync::MutexGuard;
use std::sync::atomic::Ordering;

use findit_core::delta::{COMPACT_OPS, DeltaError, FsEvent, FsEventOp, NewRecord, now_ms};
use findit_core::history;
use findit_core::ignore::strip_slash;
use findit_core::index::Kind;
use findit_core::score::{path_basename, path_dirname};

use crate::engine::{Engine, Shared};
use crate::volumes::missing_path_is_offline_locked;
use crate::walk::{is_package_name, should_index_path_kind_locked};

const APPLY_BATCH: usize = 256;
const SF_DATALESS: u32 = 0x4000_0000;

#[inline]
fn live_flags(name: &[u8], st_flags: u32) -> u8 {
    const _: () = assert!(SF_DATALESS == crate::walk::SF_DATALESS);
    u8::from(name.first() == Some(&b'.')) | if st_flags & SF_DATALESS != 0 { 2 } else { 0 }
}

#[cfg(test)]
thread_local! {
    pub(crate) static IO_OBSERVER: std::cell::RefCell<Option<Box<dyn Fn()>>> = const { std::cell::RefCell::new(None) };
}
fn observe_io() {
    #[cfg(test)]
    IO_OBSERVER.with(|observer| {
        if let Some(observer) = observer.borrow().as_ref() {
            observer();
        }
    });
}

#[derive(Clone)]
struct Stat {
    kind: Kind,
    size: u64,
    mtime_ns: i64,
    inode: u64,
    flags: u8,
}

/// rfrust M2: paths at or over `PATH_MAX` (legal on APFS, reachable only
/// relatively; M2-108) fail every path-based call with `ENAMETOOLONG`, which
/// made a live event delete or miss a deep file. Such a path is resolved as
/// (its parent opened one `openat` chunk at a time, its leaf name).
fn at_parent<T>(path: &[u8], f: impl FnOnce(&rustix::fd::OwnedFd, &[u8]) -> T) -> Option<T> {
    let cut = path.iter().rposition(|&b| b == b'/')?;
    let parent = if cut == 0 { &path[..1] } else { &path[..cut] };
    let name = &path[cut + 1..];
    if name.is_empty() {
        return None;
    }
    let dir = crate::walk::open_dir(parent).ok()?;
    Some(f(&dir, name))
}

fn is_long(path: &[u8]) -> bool {
    path.len() >= crate::walk::OPEN_CHUNK
}

fn dir_readable(path: &[u8]) -> bool {
    use rustix::fs::{Access, AtFlags};
    let mode = Access::READ_OK | Access::EXEC_OK;
    if is_long(path) {
        return at_parent(path, |dir, name| {
            rustix::fs::accessat(
                dir,
                std::ffi::OsStr::from_bytes(name),
                mode,
                AtFlags::empty(),
            )
            .is_ok()
        })
        .unwrap_or(false);
    }
    rustix::fs::access(std::ffi::OsStr::from_bytes(path), mode).is_ok()
}

fn stat_path(path: &[u8]) -> Option<Stat> {
    observe_io();
    if is_long(path) {
        return at_parent(path, stat_at).flatten();
    }
    // Not `from_utf8`: a name that is not UTF-8 (possible off APFS) exists.
    let p = std::path::Path::new(std::ffi::OsStr::from_bytes(path));
    let st = std::fs::symlink_metadata(p).ok()?;
    let ft = st.file_type();
    let name = path_basename(path);
    let kind = if ft.is_dir() {
        if is_package_name(name) {
            Kind::Package
        } else {
            Kind::Dir
        }
    } else if ft.is_file() {
        Kind::File
    } else if ft.is_symlink() {
        Kind::Symlink
    } else {
        return None;
    };
    let m = st
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    let st_flags = darwin_flags(&st);
    Some(Stat {
        kind,
        size: st.len(),
        mtime_ns: m.as_nanos() as i64,
        inode: file_inode(&st),
        flags: live_flags(name, st_flags),
    })
}

/// `fstatat(dir, name, AT_SYMLINK_NOFOLLOW)`, the long-path twin of the
/// `symlink_metadata` branch of [`stat_path`] (same fields, same flags).
fn stat_at(dir: &rustix::fd::OwnedFd, name: &[u8]) -> Option<Stat> {
    use rustix::fs::{AtFlags, FileType};
    let st = rustix::fs::statat(
        dir,
        std::ffi::OsStr::from_bytes(name),
        AtFlags::SYMLINK_NOFOLLOW,
    )
    .ok()?;
    let kind = match FileType::from_raw_mode(st.st_mode as _) {
        FileType::Directory if is_package_name(name) => Kind::Package,
        FileType::Directory => Kind::Dir,
        FileType::RegularFile => Kind::File,
        FileType::Symlink => Kind::Symlink,
        _ => return None,
    };
    let mtime_ns = (st.st_mtime as i64)
        .checked_mul(1_000_000_000)?
        .checked_add(st.st_mtime_nsec as i64)?;
    if mtime_ns < 0 {
        return None;
    }
    #[cfg(target_os = "macos")]
    let st_flags = st.st_flags;
    #[cfg(not(target_os = "macos"))]
    let st_flags = 0;
    Some(Stat {
        kind,
        size: st.st_size as u64,
        mtime_ns,
        inode: st.st_ino as u64,
        flags: live_flags(name, st_flags),
    })
}

fn darwin_flags(st: &std::fs::Metadata) -> u32 {
    #[cfg(target_os = "macos")]
    {
        use std::os::macos::fs::MetadataExt;
        st.st_flags()
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = st;
        0
    }
}

fn file_inode(st: &std::fs::Metadata) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        st.ino()
    }
    #[cfg(not(unix))]
    {
        let _ = st;
        0
    }
}

fn exists_exactly(path: &[u8]) -> bool {
    observe_io();
    if is_long(path) {
        use std::os::fd::AsRawFd;
        return at_parent(path, |dir, name| {
            findit_sys::canonical::exists_exactly_at(dir.as_raw_fd(), name)
        })
        .unwrap_or(false);
    }
    findit_sys::canonical::exists_exactly(path)
}

/// Whether `path` exists (without following a final symlink) and is a
/// directory; `None` when it does not resolve. Long paths included.
pub(crate) fn lstat_is_dir(path: &[u8]) -> Option<bool> {
    stat_path(path).map(|st| matches!(st.kind, Kind::Dir | Kind::Package))
}

// An absent resolution must not delete a newer indexed incarnation which a
// different writer installed while filesystem calls were running.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Identity {
    id: u32,
    inode: u64,
    mtime_ns: i64,
    size: u64,
    kind: Kind,
}
fn identity(sh: &Shared, path: &[u8]) -> Option<Identity> {
    let id = sh.index.lookup_path(path)?;
    let r = sh.index.get(id)?;
    Some(Identity {
        id,
        inode: r.inode,
        mtime_ns: r.mtime_ns,
        size: r.size,
        kind: r.kind,
    })
}
#[derive(Clone)]
struct Resolved {
    stat: Option<Stat>,
    exists_exactly: bool,
    tags: Option<findit_sys::tags::RawTags>,
    before: Option<Identity>,
}
pub(crate) struct ResolvedBatch {
    rows: Vec<Resolved>,
    ancestors: HashMap<Vec<u8>, Option<Stat>>,
}
/// Rename event paths whose indexed presence disagrees with the filesystem
/// as resolved for this batch: `(path, on_disk, is_dir)`. A rapid rename
/// chain (`a` → `b` → `c` inside one latency window) can be paired so that
/// the final name is never inserted or an intermediate one never removed;
/// FSEvents will not deliver those events again and a replayable snapshot
/// does not walk, so the batch is checked once after it is applied.
pub(crate) fn rename_mismatches(
    sh: &Shared,
    events: &[FsEvent],
    resolved: &ResolvedBatch,
) -> Vec<(Vec<u8>, bool, bool)> {
    let mut out = Vec::new();
    for (ev, row) in events.iter().zip(&resolved.rows) {
        if !matches!(ev.op, FsEventOp::RenamedFrom | FsEventOp::RenamedTo) {
            continue;
        }
        let p = strip_slash(ev.path);
        let on_disk = row.exists_exactly && row.stat.is_some();
        let indexed = sh.index.lookup_path(p).is_some();
        if on_disk != indexed && !out.iter().any(|(q, _, _): &(Vec<u8>, bool, bool)| q == p) {
            let is_dir = row
                .stat
                .as_ref()
                .is_some_and(|st| matches!(st.kind, Kind::Dir | Kind::Package));
            out.push((p.to_vec(), on_disk, is_dir));
        }
    }
    out
}

impl Resolved {
    fn stale_absence(&self, sh: &Shared, path: &[u8]) -> bool {
        // An already retired identity is not a newer incarnation. Its removal
        // must still reach history (the reindex/FSEvents race from item 1.11).
        (!self.exists_exactly || self.stat.is_none())
            && identity(sh, path).is_some_and(|current| self.before != Some(current))
    }
}

pub(crate) fn resolve_events(e: &Engine, events: &[FsEvent]) -> ResolvedBatch {
    let index_tags = e.config.lock().unwrap().index_tags;
    // Only copy identities and missing ancestor paths under shared; no I/O.
    let (before, mut ancestors) = {
        let sh = e.shared.lock().unwrap();
        let before: Vec<_> = events
            .iter()
            .map(|ev| identity(&sh, strip_slash(ev.path)))
            .collect();
        let mut ancestors = HashMap::new();
        for ev in events {
            // Include the event path for DirChanged/MustRescan ensure_dir.
            let mut path = Some(strip_slash(ev.path));
            while let Some(p) = path {
                if sh.index.lookup_path(p).is_some() {
                    break;
                }
                ancestors.entry(p.to_vec()).or_insert(None);
                path = path_dirname(p);
            }
        }
        (before, ancestors)
    };
    let rows = events
        .iter()
        .zip(before)
        .map(|(ev, before)| {
            let path = strip_slash(ev.path);
            let exact = exists_exactly(path);
            let stat = stat_path(path);
            let tags = if index_tags && stat.is_some() {
                observe_io();
                Some(findit_sys::tags::read(path))
            } else {
                None
            };
            Resolved {
                stat,
                exists_exactly: exact,
                tags,
                before,
            }
        })
        .collect();
    for (path, stat) in &mut ancestors {
        *stat = stat_path(path);
    }
    ResolvedBatch { rows, ancestors }
}

fn is_root(sh: &Shared, path: &[u8]) -> bool {
    sh.roots.iter().any(|r| strip_slash(r) == path)
}

fn note_git_policy(e: &Engine, sh: &mut Shared, path: &[u8]) {
    let name = path_basename(path);
    if name != b".gitignore" && name != b".git" {
        return;
    }
    if let Some(parent) = path_dirname(path) {
        e.enqueue_rescan(sh, parent);
    }
}

fn ensure_dir(
    e: &Engine,
    sh: &mut Shared,
    path: &[u8],
    ancestors: &HashMap<Vec<u8>, Option<Stat>>,
) -> Option<u32> {
    let p = strip_slash(path);
    if let Some(id) = sh.index.lookup_path(p) {
        return Some(id);
    }
    if !should_index_path_kind_locked(e, sh, p, true) {
        return None;
    }
    let parent = path_dirname(p)?;
    ensure_dir(e, sh, parent, ancestors)?;
    let st = ancestors.get(p)?.as_ref()?;
    if st.kind != Kind::Dir && st.kind != Kind::Package {
        return None;
    }
    let name = path_basename(p);
    let id = sh
        .delta
        .insert(
            &mut sh.index,
            NewRecord {
                parent_path: parent,
                name,
                kind: st.kind,
                flags: st.flags,
                size: st.size,
                mtime_ns: st.mtime_ns,
                inode: st.inode,
                volume_id: 0,
            },
        )
        .ok()?;
    // L-05/L-06: an ancestor first seen through a descendant's event (a moved-in
    // tree whose deepest event arrives first, or `mkdir -p`) is a new directory
    // exactly like one seen through its own event: record its creation and
    // populate it, or its other children stay unknown until a full reconcile.
    // Its own event, if any, then finds it indexed and does nothing twice.
    e.history_hook(history::Kind::Create, b"", p);
    e.enqueue_rescan_with_fresh(sh, p, true);
    Some(id)
}

fn content_changed(sh: &Shared, path: &[u8]) {
    if let Some(c) = &sh.content {
        if c.read_only {
            c.on_changed(path);
        } else if let Some(id) = sh.index.lookup_path(path) {
            // Match Zig content::onChanged: enqueue the indexed identity so a
            // directory metadata update cannot forget all descendant bodies.
            c.enqueue(id);
        }
    }
}

fn content_removed(sh: &Shared, path: &[u8]) {
    if let Some(c) = &sh.content {
        c.on_removed(path);
    }
}

fn refresh_tags(sh: &mut Shared, id: u32, resolved: &Resolved) {
    let Some(tags) = &resolved.tags else {
        return;
    };
    let previous = sh.tags.get(id);
    sh.tags.put(id, tags);
    if previous != sh.tags.get(id) {
        // Finder can change only the xattr, leaving size and mtime unchanged.
        sh.delta.touch();
    }
}

#[allow(clippy::collapsible_if)]
fn upsert(
    e: &Engine,
    sh: &mut Shared,
    path: &[u8],
    resolved: &Resolved,
    ancestors: &HashMap<Vec<u8>, Option<Stat>>,
) {
    sh.index.flush_tombstones();
    let p = strip_slash(path);
    if resolved.stale_absence(sh, p) {
        return;
    }
    e.root_ignores.note_path_changed(p);
    note_git_policy(e, sh, p);
    if path_basename(p) == b".git" {
        if let Some(parent) = path_dirname(p) {
            if ensure_dir(e, sh, parent, ancestors).is_some() {
                if let Some(pid) = sh.index.lookup_path(parent) {
                    sh.repo.assign_subtree(&mut sh.index, pid);
                }
            }
        }
        return;
    }
    if !is_root(sh, p) && !resolved.exists_exactly {
        if missing_path_is_offline_locked(e, sh, p) {
            return;
        }
        if sh.delta.remove(&mut sh.index, p) {
            e.history_hook(history::Kind::Delete, p, b"");
            content_removed(sh, p);
        }
        return;
    }
    let Some(st) = &resolved.stat else {
        if missing_path_is_offline_locked(e, sh, p) {
            return;
        }
        if sh.delta.remove(&mut sh.index, p) {
            content_removed(sh, p);
        }
        return;
    };
    let is_dir = st.kind == Kind::Dir || st.kind == Kind::Package;
    if !should_index_path_kind_locked(e, sh, p, is_dir) {
        if resolved.before != identity(sh, p) {
            return;
        }
        if sh.delta.remove(&mut sh.index, p) {
            content_removed(sh, p);
        }
        return;
    }
    if let Some(id) = sh.index.lookup_path(p)
        && let Some(r) = sh.index.get(id)
    {
        if r.kind == st.kind {
            let old_flags = r.flags;
            let meta_changed =
                r.size != st.size || r.mtime_ns != st.mtime_ns || r.inode != st.inode;
            if meta_changed {
                sh.delta.update_meta(&mut sh.index, p, st.size, st.mtime_ns);
                if let Some(updated) = sh.index.get_mut(id) {
                    updated.inode = st.inode;
                    updated.flags = (updated.flags & !3) | (st.flags & 3);
                }
                content_changed(sh, p);
            } else if (old_flags & 3) != (st.flags & 3) {
                if let Some(updated) = sh.index.get_mut(id) {
                    updated.flags = (updated.flags & !3) | (st.flags & 3);
                }
                sh.delta.stats.updates += 1;
                sh.delta.touch();
            }
            // A folder that became unreadable (access revoked) is rescanned
            // so it is flagged and reported, like one found by a walk.
            if st.kind == Kind::Dir && (old_flags & 4 != 0 || !dir_readable(p)) {
                e.enqueue_rescan(sh, p);
            }
            refresh_tags(sh, id, resolved);
            return;
        }
        // A stale kind must not replace a newer directory/file incarnation.
        if resolved.before != identity(sh, p) {
            return;
        }
        if sh.delta.remove(&mut sh.index, p) {
            content_removed(sh, p);
        }
    }
    let Some(parent) = path_dirname(p) else {
        return;
    };
    if ensure_dir(e, sh, parent, ancestors).is_none() {
        return;
    }
    let name = path_basename(p);
    if let Ok(id) = sh.delta.insert(
        &mut sh.index,
        NewRecord {
            parent_path: parent,
            name,
            kind: st.kind,
            flags: st.flags,
            size: st.size,
            mtime_ns: st.mtime_ns,
            inode: st.inode,
            volume_id: 0,
        },
    ) {
        e.history_hook(history::Kind::Create, b"", p);
        if st.kind == Kind::File {
            content_changed(sh, p);
        }
        if st.kind == Kind::Dir {
            e.enqueue_rescan_with_fresh(sh, p, true);
        }
        refresh_tags(sh, id, resolved);
    }
}

fn remove_or_refresh(
    e: &Engine,
    sh: &mut Shared,
    path: &[u8],
    is_dir: bool,
    resolved: &Resolved,
    ancestors: &HashMap<Vec<u8>, Option<Stat>>,
) {
    if resolved.stale_absence(sh, path) {
        return;
    }
    e.root_ignores.note_path_changed(path);
    note_git_policy(e, sh, path);
    if resolved.exists_exactly {
        upsert(e, sh, path, resolved, ancestors);
        return;
    }
    if missing_path_is_offline_locked(e, sh, path) {
        return;
    }
    let removed = sh.delta.remove_deferred(&mut sh.index, path);
    // A reindex can clear the old record before FSEvents delivers its removal,
    // even after a synchronous stream flush. The event still establishes a
    // deletion; its lineage must not depend on that retired record's presence.
    // Recheck policy for missing identities so ignored/unwatched paths cannot
    // enter history. Existing indexed removals retain their original policy.
    if removed || should_index_path_kind_locked(e, sh, path, is_dir) {
        e.history_hook(history::Kind::Delete, path, b"");
    }
    if removed {
        content_removed(sh, path);
    }
}

// Advance expected identities only for paths this batch changes, and only
// when the identity before our mutation still matches the captured one. An
// unrelated writer's newer incarnation never becomes authorized for removal.
fn affected_expectations(
    sh: &Shared,
    events: &[FsEvent],
    expected: &[Option<Identity>],
    path: &[u8],
    source: Option<&[u8]>,
) -> Vec<usize> {
    events
        .iter()
        .enumerate()
        .filter_map(|(i, ev)| {
            let p = strip_slash(ev.path);
            let affected = findit_core::ignore::under_root(p, strip_slash(path))
                || source.is_some_and(|s| findit_core::ignore::under_root(p, strip_slash(s)));
            (affected && expected[i] == identity(sh, p)).then_some(i)
        })
        .collect()
}
fn advance_expectations(
    sh: &Shared,
    events: &[FsEvent],
    expected: &mut [Option<Identity>],
    affected: &[usize],
) {
    for &i in affected {
        expected[i] = identity(sh, strip_slash(events[i].path));
    }
}

/// Applies a coalesced batch, yielding only when no rename source is pending.
/// Each event finishes its index/history/content update before readers resume.
pub(crate) fn apply_fs_events<'a>(
    e: &'a Engine,
    mut sh: MutexGuard<'a, Shared>,
    events: &[FsEvent],
    resolved: &ResolvedBatch,
) -> MutexGuard<'a, Shared> {
    let mut pending: Vec<(u64, usize)> = Vec::new();
    let mut expected: Vec<_> = resolved.rows.iter().map(|row| row.before).collect();
    for (event_index, ev) in events.iter().enumerate() {
        let mut row = resolved.rows[event_index].clone();
        row.before = expected[event_index];
        let row = &row;
        let source_path = (ev.op == FsEventOp::RenamedTo && ev.inode != 0)
            .then(|| {
                pending
                    .iter()
                    .find(|(ino, _)| *ino == ev.inode)
                    .map(|(_, i)| events[*i].path)
            })
            .flatten();
        let affected = affected_expectations(&sh, events, &expected, ev.path, source_path);
        let ancestors = &resolved.ancestors;
        if ev.op != FsEventOp::Removed {
            sh.index.flush_tombstones();
        }
        match ev.op {
            FsEventOp::Created | FsEventOp::Modified => upsert(e, &mut sh, ev.path, row, ancestors),
            FsEventOp::Removed => remove_or_refresh(e, &mut sh, ev.path, ev.is_dir, row, ancestors),
            FsEventOp::RenamedFrom => {
                if ev.inode != 0 && pending.len() < APPLY_BATCH {
                    pending.push((ev.inode, event_index));
                } else {
                    remove_or_refresh(e, &mut sh, ev.path, ev.is_dir, row, ancestors);
                }
            }
            FsEventOp::RenamedTo => {
                let from = if ev.inode != 0 {
                    pending
                        .iter()
                        .position(|(ino, _)| *ino == ev.inode)
                        .map(|i| pending.swap_remove(i).1)
                } else {
                    None
                };
                if let Some(from_index) = from {
                    let f = events[from_index].path;
                    let mut source = resolved.rows[from_index].clone();
                    source.before = expected[from_index];
                    let source = &source;
                    e.root_ignores.note_path_changed(f);
                    e.root_ignores.note_path_changed(ev.path);
                    let ok = {
                        let shared = &mut *sh;
                        shared.delta.rename(&mut shared.index, f, ev.path)
                    };
                    if !ok {
                        remove_or_refresh(e, &mut sh, f, ev.is_dir, source, ancestors);
                        upsert(e, &mut sh, ev.path, row, ancestors);
                    } else if ev.refresh_source && source.exists_exactly {
                        upsert(e, &mut sh, f, source, ancestors);
                    }
                    e.history_hook(history::Kind::Rename, f, ev.path);
                    content_removed(&sh, f);
                    content_changed(&sh, ev.path);
                } else {
                    upsert(e, &mut sh, ev.path, row, ancestors);
                }
            }
            FsEventOp::DirChanged | FsEventOp::MustRescan => {
                if ensure_dir(e, &mut sh, ev.path, ancestors).is_some() {
                    e.enqueue_rescan(&mut sh, ev.path);
                } else if ev.op == FsEventOp::MustRescan && is_root(&sh, ev.path) {
                    Engine::enqueue_full_rescan(&mut sh);
                }
            }
        }
        advance_expectations(&sh, events, &mut expected, &affected);
        // A RenamedFrom/To pair is indivisible. Pending event indices do not
        // borrow shared, but readers must not see the intermediate identity.
        if pending.is_empty() {
            sh = e.yield_to_search(sh);
        }
    }
    for (_, event_index) in pending {
        let ev = &events[event_index];
        let affected = affected_expectations(&sh, events, &expected, ev.path, None);
        let mut row = resolved.rows[event_index].clone();
        row.before = expected[event_index];
        remove_or_refresh(e, &mut sh, ev.path, ev.is_dir, &row, &resolved.ancestors);
        advance_expectations(&sh, events, &mut expected, &affected);
        sh = e.yield_to_search(sh);
    }
    sh.index.flush_tombstones();
    e.record_count
        .store(sh.index.live_count(), Ordering::Release);
    e.last_fsevent_ms.store(now_ms(), Ordering::Release);
    if sh.delta.ops_since_compact() >= COMPACT_OPS {
        e.request_compact();
    }
    let _ = DeltaError::ParentNotIndexed;
    sh
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Options;

    #[test]
    fn darwin_flags_and_live_fsevent_preserve_dataless_is_cloud() {
        assert_eq!(SF_DATALESS, 0x4000_0000);
        assert_eq!(live_flags(b"cloud.txt", SF_DATALESS), 2);
        assert_eq!(live_flags(b".hidden-cloud.txt", SF_DATALESS), 3);

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let plain = root.join("plain.txt");
        let cloud = root.join("cloud.txt");
        std::fs::write(&plain, b"plain").unwrap();
        std::fs::write(&cloud, b"cloud").unwrap();

        #[cfg(target_os = "macos")]
        {
            // Verify both `stat_path` (via `darwin_flags`) and `stat_at`
            // propagate real BSD `st_flags` instead of hardcoding 0.
            let hidden = root.join("uf-hidden.txt");
            std::fs::write(&hidden, b"x").unwrap();
            let status = std::process::Command::new("/usr/bin/chflags")
                .arg("hidden")
                .arg(&hidden)
                .status()
                .unwrap();
            assert!(status.success());
            const UF_HIDDEN: u32 = 0x8000;
            let meta = std::fs::symlink_metadata(&hidden).unwrap();
            assert_ne!(darwin_flags(&meta) & UF_HIDDEN, 0);
            let dir_fd = crate::walk::open_dir(root.as_os_str().as_bytes()).unwrap();
            let st_at = stat_at(&dir_fd, b"uf-hidden.txt").unwrap();
            assert_eq!(st_at.flags & 1, 0); // UF_HIDDEN is BSD user flag, not dot-prefix
            let st_raw = rustix::fs::statat(
                &dir_fd,
                std::ffi::OsStr::from_bytes(b"uf-hidden.txt"),
                rustix::fs::AtFlags::SYMLINK_NOFOLLOW,
            )
            .unwrap();
            assert_ne!(st_raw.st_flags & UF_HIDDEN, 0);
        }

        let engine =
            Engine::create(Options::new(vec![root.as_os_str().as_bytes().to_vec()])).unwrap();
        engine.wait_idle();
        engine.watcher.stop();

        let cloud_bytes = cloud.as_os_str().as_bytes();
        let mut st = stat_path(cloud_bytes).unwrap();
        st.flags = live_flags(b"cloud.txt", SF_DATALESS);
        let events = [FsEvent {
            root_id: 0,
            op: FsEventOp::Modified,
            path: cloud_bytes,
            event_id: 1,
            inode: st.inode,
            volume_id: 0,
            is_dir: false,
            refresh_source: false,
        }];
        let resolved = ResolvedBatch {
            rows: vec![Resolved {
                stat: Some(st.clone()),
                exists_exactly: true,
                tags: None,
                before: {
                    let sh = engine.shared.lock().unwrap();
                    identity(&sh, cloud_bytes)
                },
            }],
            ancestors: HashMap::new(),
        };
        {
            let sh = engine.shared.lock().unwrap();
            drop(apply_fs_events(&engine, sh, &events, &resolved));
        }

        // Subsequent metadata-unchanged live event must preserve FLAG_DATALESS.
        let resolved_again = ResolvedBatch {
            rows: vec![Resolved {
                stat: Some(st),
                exists_exactly: true,
                tags: None,
                before: {
                    let sh = engine.shared.lock().unwrap();
                    identity(&sh, cloud_bytes)
                },
            }],
            ancestors: HashMap::new(),
        };
        {
            let sh = engine.shared.lock().unwrap();
            drop(apply_fs_events(&engine, sh, &events, &resolved_again));
        }

        let hits = engine.query(b"is:cloud");
        assert_eq!(hits.items.len(), 1);
        assert_eq!(hits.path(0), cloud_bytes);
        assert_ne!(hits.items[0].file_flags & (1 << 1), 0);

        engine.destroy();
    }
}
