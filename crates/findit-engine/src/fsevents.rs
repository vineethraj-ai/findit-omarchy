//! Engine-facing FSEvents policy, live application, and snapshot cursor handoff.
//! Platform watcher calls and stream lifecycle live in `findit-sys`.

use std::path::PathBuf;
use std::sync::Weak;

use findit_sys::fsevents::{BatchPreparation, FsWatcher as SysWatcher};

use crate::engine::Engine;
use crate::status::IndexState;
use crate::watch::{Cursor, Stats, Watcher};

pub struct EngineWatcher {
    inner: SysWatcher,
}

impl EngineWatcher {
    pub fn new(
        persist: Option<PathBuf>,
        engine: Weak<Engine>,
        latency: Option<f64>,
        fake_applier: bool,
    ) -> Self {
        let cursor_engine = engine.clone();
        let policy_engine = engine.clone();
        let inner = SysWatcher::new(
            persist,
            Box::new(move |events| {
                let Some(eng) = engine.upgrade() else {
                    return false;
                };
                eng.apply_live(events);
                if fake_applier {
                    record_fake_history(&eng, events);
                }
                true
            }),
        )
        .with_latency(latency)
        .with_cursor_sink(std::sync::Arc::new(move |cursor| {
            if let Some(engine) = cursor_engine.upgrade() {
                engine.set_cursor(cursor.root_id, cursor.dev, cursor.last_id);
            }
        }))
        .with_batch_policy(std::sync::Arc::new(move |pending, roots| {
            let Some(engine) = policy_engine.upgrade() else {
                return BatchPreparation::Drop;
            };
            prepare_batch(&engine, pending, roots)
        }));
        Self { inner }
    }
}

impl Watcher for EngineWatcher {
    fn start(&self, roots: &[Vec<u8>]) -> Result<(), String> {
        let (streams, latency_ms) = self.inner.start(roots)?;
        crate::log_info!("fsevents: watching {streams} root(s), latency {latency_ms} ms");
        Ok(())
    }
    fn stop(&self) {
        self.inner.stop();
    }
    fn set_cursor(&self, root_id: u32, dev: i32, last_id: u64) {
        self.inner.set_cursor(root_id, dev, last_id);
    }
    fn get_cursor(&self, root_id: u32) -> Option<Cursor> {
        self.inner.get_cursor(root_id).map(|c| Cursor {
            root_id: c.root_id,
            dev: c.dev,
            last_id: c.last_id,
        })
    }
    fn flush_sync(&self, timeout_ms: u64) {
        self.inner.flush_sync(timeout_ms);
    }
    fn last_event_ms(&self) -> u64 {
        self.inner.last_event_ms()
    }
    fn stats(&self) -> Stats {
        let s = self.inner.stats();
        Stats {
            events_received: s.events_received,
            filtered: s.filtered,
            batches_applied: s.batches_applied,
            events_applied: s.events_applied,
            coalesced: s.coalesced,
            renames_paired: s.renames_paired,
            overflow_rescans: s.overflow_rescans,
            apply_errors: s.apply_errors,
            fake_applies: s.fake_applies,
            dropped: s.dropped,
        }
    }
    fn is_watching(&self) -> bool {
        self.inner.is_watching()
    }
    fn can_replay_snapshot(&self, roots: &[Vec<u8>], table: &[u8]) -> bool {
        self.inner.can_replay_snapshot(roots, table)
    }
}

/// `fsevents_darwin.zig:690–752`: filter before pairing and use indexed inodes.
pub(crate) fn prepare_batch(
    engine: &Engine,
    pending: &mut Vec<findit_sys::fsevents::Raw>,
    roots: &[String],
) -> BatchPreparation {
    match engine.get_state() {
        IndexState::Ready | IndexState::Refreshing => {}
        IndexState::Error => return BatchPreparation::Drop,
        IndexState::Walking => {
            // L-09: changes held back while a full walk runs overlap it.
            crate::overlap::note_held(engine, pending);
            return BatchPreparation::Wait;
        }
        _ => return BatchPreparation::Wait,
    }
    use findit_sys::fsevents::flag as f;
    if pending.iter().any(|raw| {
        raw.flags & (f::MOUNT | f::UNMOUNT | f::ROOT_CHANGED) != 0
            || roots
                .get(raw.root as usize)
                .is_some_and(|root| root == raw.path.trim_end_matches('/'))
    }) {
        crate::volumes::poll_now(engine);
    }
    pending.retain(|raw| !crate::volumes::is_under_offline_root(engine, raw.path.as_bytes()));
    let config = engine.config.lock().unwrap();
    let stream_bits = f::MUST_SCAN
        | f::USER_DROPPED
        | f::KERNEL_DROPPED
        | f::IDS_WRAPPED
        | f::ROOT_CHANGED
        | f::MOUNT
        | f::UNMOUNT
        | f::HISTORY_DONE;
    pending.retain(|raw| {
        if raw.flags & stream_bits != 0 {
            return true;
        }
        let Some(root) = roots.get(raw.root as usize) else {
            return true;
        };
        let path = raw.path.as_bytes();
        if config.exclude_paths.iter().any(|excluded| {
            path.starts_with(excluded)
                && (path.len() == excluded.len() || path.get(excluded.len()) == Some(&b'/'))
        }) {
            return false;
        }
        let root = root.as_bytes();
        let relative = if path.starts_with(root)
            && (path.len() == root.len() || path.get(root.len()) == Some(&b'/'))
        {
            &path[root.len()..]
        } else {
            path
        };
        let mut components = relative
            .split(|&b| b == b'/')
            .filter(|p| !p.is_empty())
            .peekable();
        while let Some(component) = components.next() {
            if component == b".git" && components.peek().is_none() {
                break;
            }
            if (component.first() == Some(&b'.') && !config.index_hidden_files)
                || crate::walk::IGNORE_NAMES.contains(&component)
                || config.exclude_names.iter().any(|name| name == component)
            {
                return false;
            }
        }
        true
    });
    drop(config);
    let shared = engine.shared.lock().unwrap();
    BatchPreparation::Ready(
        pending
            .iter()
            .filter(|raw| raw.flags & f::RENAMED != 0)
            .filter_map(|raw| {
                let id = shared.index.lookup_path(raw.path.as_bytes())?;
                let record = shared.index.get(id)?;
                (record.kind == findit_core::index::Kind::File)
                    .then(|| (raw.path.clone(), record.inode))
            })
            .collect(),
    )
}

// Zig's explicit fake mode now uses the real delta applier, then additionally
// calls recordHistory (fsevents_darwin.zig:779-784,1303-1309). Preserve that
// historical duplicate-history behavior rather than resurrecting the dead stand-in.
fn record_fake_history(engine: &Engine, events: &[findit_core::delta::FsEvent<'_>]) {
    use findit_core::delta::FsEventOp;
    use findit_core::history::Kind;
    let mut i = 0;
    while i < events.len() {
        let event = &events[i];
        match event.op {
            FsEventOp::RenamedFrom
                if events
                    .get(i + 1)
                    .is_some_and(|next| next.op == FsEventOp::RenamedTo) =>
            {
                engine
                    .history
                    .record(Kind::Rename, event.path, events[i + 1].path);
                i += 1;
            }
            FsEventOp::Removed | FsEventOp::RenamedFrom => {
                engine.history.record(Kind::Delete, event.path, b"");
            }
            FsEventOp::Created | FsEventOp::RenamedTo => {
                engine.history.record(Kind::Create, b"", event.path);
            }
            _ => {}
        }
        i += 1;
    }
}
