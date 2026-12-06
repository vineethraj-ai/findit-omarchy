//! Walk / live-event overlap repair (L-09; M2-104 lifecycle bug 1).
//!
//! A walk lists a directory, then inserts what it listed; a reconcile walk
//! also sweeps records it did not list. Live FSEvents batches are applied
//! concurrently. A change applied between a walk's `readdir` and its insert
//! or sweep is overwritten: a file the watcher removed is re-inserted (a stale
//! name) and a file the watcher created is swept (a missing name). Neither is
//! repaired later, because the watcher already delivered those events and a
//! replayable snapshot does not walk again.
//!
//! Contract: every path named by a live event applied while a walk is in
//! progress (and inside that walk's scope) is recorded. When the walk
//! finishes, each recorded path is re-checked against the filesystem with a
//! synthetic `Created` (exists) or `Removed` (absent) event. Live application
//! is stat-validated, so the re-check converges whatever the interleaving and
//! is idempotent with any later live event. History is not recorded for the
//! re-check: the original live events already were. If more than
//! [`MAX_PATHS`] distinct paths change during one walk the index is marked
//! diverged: snapshots written while diverged carry no FSEvents cursor, so
//! the next start reconciles instead of replaying the journal. A completed
//! root walk without overflow clears the mark.
//!
//! During a *full* walk the watcher holds events back instead of applying
//! them ([`note_held`]); the parent folder of each is reconciled once the walk
//! ends, and the index is marked diverged so the next start runs one
//! reconcile walk instead of replaying the journal. Together these make the
//! index converge to the disk even when a rapid rename chain held during the
//! walk is applied incompletely (the journal will not deliver it again).
use std::collections::HashSet;
use std::sync::atomic::Ordering;

use findit_core::delta::{FsEvent, FsEventOp};
use findit_core::ignore::strip_slash;
use findit_core::index::Kind;

use crate::engine::Engine;

/// Distinct paths re-checked after one walk before the index is marked diverged.
pub const MAX_PATHS: usize = 65_536;

#[derive(Default)]
pub struct Log {
    walking: bool,
    /// The current walk is a full walk (first index or explicit reindex).
    full: bool,
    /// The walk's subtree; `None` while walking every root.
    scope: Option<Vec<u8>>,
    paths: HashSet<Vec<u8>>,
    overflow: bool,
    /// Parent folders of FSEvents held back (not applied) while a full walk
    /// runs; each is reconciled once the walk ends.
    held: HashSet<Vec<u8>>,
    held_overflow: bool,
}

/// Distinct folders reconciled after a full walk before falling back to a
/// reconcile of every root.
pub const MAX_HELD_DIRS: usize = 1024;

/// Records the parent folder of every event the watcher holds back during a
/// full walk. A full walk lists each folder once; changes made in a folder
/// after it was listed reach the index only through these held events, and a
/// rapid create/rename/delete chain can be applied incompletely once they are
/// released. Reconciling the folders afterwards lists them again from disk.
pub(crate) fn note_held(e: &Engine, pending: &[findit_sys::fsevents::Raw]) {
    let mut log = e.overlap.lock().unwrap();
    if log.held_overflow {
        return;
    }
    for raw in pending {
        let p = strip_slash(raw.path.as_bytes());
        let Some(cut) = p.iter().rposition(|&b| b == b'/') else {
            continue;
        };
        let dir = if cut == 0 { &p[..1] } else { &p[..cut] };
        if log.held.contains(dir) {
            continue;
        }
        if log.held.len() >= MAX_HELD_DIRS {
            log.held_overflow = true;
            log.held = HashSet::new();
            return;
        }
        log.held.insert(dir.to_vec());
    }
}

fn in_scope(scope: Option<&[u8]>, path: &[u8]) -> bool {
    scope.is_none_or(|s| {
        path == s || (path.len() > s.len() && path.starts_with(s) && path[s.len()] == b'/')
    })
}

/// Records the paths of a live batch. The caller holds the log for the whole
/// application, so a walk cannot begin or end between this and the apply.
pub(crate) fn note(log: &mut Log, events: &[FsEvent]) {
    if !log.walking || log.overflow {
        return;
    }
    for ev in events {
        if matches!(ev.op, FsEventOp::DirChanged | FsEventOp::MustRescan) {
            continue; // these already enqueue their own rescan
        }
        let p = strip_slash(ev.path);
        if p.is_empty() || !in_scope(log.scope.as_deref(), p) {
            continue;
        }
        if log.paths.len() >= MAX_PATHS {
            log.overflow = true;
            log.paths = HashSet::new();
            return;
        }
        log.paths.insert(p.to_vec());
    }
}

/// Starts recording for a walk over `scope` (`None` = every root).
pub(crate) fn begin(e: &Engine, scope: Option<&[u8]>, full: bool) {
    let mut log = e.overlap.lock().unwrap();
    log.walking = true;
    log.full = full;
    log.scope = scope.map(|s| strip_slash(s).to_vec());
    log.paths.clear();
    log.overflow = false;
}

/// Ends recording and re-checks what changed during the walk. Call without
/// holding `shared`; `completed` is false for a stopped or failed walk.
pub(crate) fn finish(e: &Engine, completed: bool, root_walk: bool) -> usize {
    finish_with(e, completed, root_walk, || {})
}

/// Tests can deliver a real live-event batch between synthetic recheck batches.
pub(crate) fn finish_with(
    e: &Engine,
    completed: bool,
    root_walk: bool,
    mut between_chunks: impl FnMut(),
) -> usize {
    let (paths, overflow, held, held_overflow, full) = {
        let mut log = e.overlap.lock().unwrap();
        log.walking = false;
        log.scope = None;
        (
            std::mem::take(&mut log.paths),
            std::mem::take(&mut log.overflow),
            std::mem::take(&mut log.held),
            std::mem::take(&mut log.held_overflow),
            std::mem::take(&mut log.full),
        )
    };
    if !completed {
        return 0;
    }
    // A full walk that overlapped changes is followed by a reconcile walk at
    // the next start (no FSEvents cursor is saved meanwhile); a completed
    // reconcile walk of every root clears the mark. This bounds the cost to
    // one extra reconcile per overlapped full walk.
    let held_any = held_overflow || !held.is_empty();
    if root_walk && full && held_any {
        e.index_diverged.store(true, Ordering::Release);
    }
    if held_any {
        let mut sh = e.shared.lock().unwrap();
        if held_overflow {
            Engine::enqueue_full_rescan(&mut sh);
        } else {
            let mut dirs: Vec<Vec<u8>> = held.into_iter().collect();
            dirs.sort();
            for dir in &dirs {
                if sh.index.lookup_path(dir).is_some() {
                    e.enqueue_rescan(&mut sh, dir);
                }
            }
        }
    }
    if overflow {
        e.index_diverged.store(true, Ordering::Release);
        crate::log_warn!(
            "walk overlap: more than {MAX_PATHS} paths changed during the walk; \
             the next start reconciles instead of replaying"
        );
        return 0;
    }
    if root_walk && !full {
        e.index_diverged.store(false, Ordering::Release);
    }
    if paths.is_empty() {
        return 0;
    }
    let mut paths: Vec<Vec<u8>> = paths.into_iter().collect();
    paths.sort(); // parents before children
    let indexed_dirs: Vec<bool> = {
        let sh = e.shared.lock().unwrap();
        paths
            .iter()
            .map(|p| {
                sh.index
                    .lookup_path(p)
                    .and_then(|id| sh.index.get(id))
                    .is_some_and(|r| matches!(r.kind, Kind::Dir | Kind::Package))
            })
            .collect()
    };
    // rfrust M2: resolve filesystem state outside `e.shared` so disk I/O never blocks queries.
    let kinds: Vec<(bool, bool)> = paths
        .iter()
        .zip(indexed_dirs)
        .map(|(p, indexed_dir)| match crate::live::lstat_is_dir(p) {
            Some(is_dir) => (true, is_dir),
            None => (false, indexed_dir),
        })
        .collect();
    let events: Vec<FsEvent> = paths
        .iter()
        .zip(&kinds)
        .map(|(p, &(exists, is_dir))| FsEvent {
            root_id: 0,
            op: if exists {
                FsEventOp::Created
            } else {
                FsEventOp::Removed
            },
            path: p,
            event_id: 0,
            inode: 0,
            volume_id: 0,
            is_dir,
            refresh_source: false,
        })
        .collect();
    // rfrust M3: the mute travels with each chunk (set and cleared under
    // the overlap lock), so a real batch applied between chunks keeps its
    // history.
    for (i, chunk) in events.chunks(4096).enumerate() {
        if i > 0 {
            between_chunks();
        }
        e.apply_live_with(chunk, true);
    }
    e.overlap_rechecks
        .fetch_add(events.len() as u64, Ordering::AcqRel);
    crate::log_info!(
        "walk overlap: re-checked {} path(s) changed during the walk",
        events.len()
    );
    events.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Options;
    use std::os::unix::ffi::OsStrExt;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn finish_with_runs_lstat_outside_shared_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let file = root.join("overlap.txt");
        std::fs::write(&file, b"hi").unwrap();

        let engine =
            Engine::create(Options::new(vec![root.as_os_str().as_bytes().to_vec()])).unwrap();
        engine.wait_idle();
        engine.watcher.stop();

        begin(&engine, None, false);
        let file_bytes = file.as_os_str().as_bytes();
        {
            let mut log = engine.overlap.lock().unwrap();
            note(
                &mut log,
                &[FsEvent {
                    root_id: 0,
                    op: FsEventOp::Modified,
                    path: file_bytes,
                    event_id: 1,
                    inode: 0,
                    volume_id: 0,
                    is_dir: false,
                    refresh_source: false,
                }],
            );
        }

        let probe_engine = Arc::clone(&engine);
        let observed = Arc::new(AtomicBool::new(false));
        let observed_flag = Arc::clone(&observed);
        crate::live::IO_OBSERVER.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                observed_flag.store(true, Ordering::Release);
                assert!(
                    probe_engine.shared.try_lock().is_ok(),
                    "e.shared must NOT be locked during lstat_is_dir / live I/O"
                );
            }));
        });
        let rechecked = finish(&engine, true, true);
        crate::live::IO_OBSERVER.with(|slot| {
            *slot.borrow_mut() = None;
        });

        assert_eq!(rechecked, 1);
        assert!(observed.load(Ordering::Acquire));
        engine.destroy();
    }
}
