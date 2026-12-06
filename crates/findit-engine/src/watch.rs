//! Filesystem watcher seam. S3a ships only the stub (`engine/src/watch_stub.zig`):
//! no live updates, `is_watching() == false`, every hook a no-op. S3b adds the
//! FSEvents implementation in `findit-sys` behind this trait.

pub const CURSOR_NAME: &str = "fsevents.cursor";
pub const MAX_ROOTS: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Cursor {
    pub root_id: u32,
    pub dev: i32,
    pub last_id: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Stats {
    pub events_received: u64,
    pub filtered: u64,
    pub batches_applied: u64,
    pub events_applied: u64,
    pub coalesced: u64,
    pub renames_paired: u64,
    pub overflow_rescans: u64,
    pub apply_errors: u64,
    pub fake_applies: u64,
    pub dropped: u64,
}

/// Engine-facing watcher API. Implementations must be safe to call from any thread.
pub trait Watcher: Send + Sync {
    /// Starts watching `roots`; failure is logged, never fatal (`watch_stub.zig:start`).
    fn start(&self, roots: &[Vec<u8>]) -> Result<(), String>;
    fn stop(&self);
    fn set_cursor(&self, root_id: u32, dev: i32, last_id: u64);
    fn get_cursor(&self, root_id: u32) -> Option<Cursor>;
    /// Delivers in-flight events and waits until applied (bounded). No-op in the stub.
    fn flush_sync(&self, timeout_ms: u64);
    fn last_event_ms(&self) -> u64;
    fn stats(&self) -> Stats;
    /// False for the stub: callers tell the user the index is walk-only.
    fn is_watching(&self) -> bool;
    /// `fsevents.canReplaySnapshot(roots, cursor_bytes)`: whether a persisted
    /// cursor table lets the watcher resume without a reconcile walk.
    fn can_replay_snapshot(&self, roots: &[Vec<u8>], cursor_table: &[u8]) -> bool;
}
