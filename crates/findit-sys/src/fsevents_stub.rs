//! Unsupported-platform FSEvents API. No live watching or replay is available.
pub use crate::fsevents_common::*;
use std::path::PathBuf;

pub struct FsWatcher;
impl FsWatcher {
    pub fn new(_persist: Option<PathBuf>, _apply: Apply) -> Self {
        Self
    }
    pub fn with_cursor_sink(self, _sink: CursorSink) -> Self {
        self
    }
    pub fn with_batch_policy(self, _prepare: PrepareBatch) -> Self {
        self
    }
    pub fn with_latency(self, _latency: Option<f64>) -> Self {
        self
    }
    pub fn start(&self, _roots: &[Vec<u8>]) -> Result<(usize, u64), String> {
        Err("FSEvents is only available on macOS".into())
    }
    pub fn stop(&self) {}
    pub fn flush_sync(&self, _timeout_ms: u64) {}
    pub fn stats(&self) -> Stats {
        Stats::default()
    }
    pub fn is_watching(&self) -> bool {
        false
    }
    pub fn last_event_ms(&self) -> u64 {
        0
    }
    pub fn get_cursor(&self, _root: u32) -> Option<Cursor> {
        None
    }
    pub fn set_cursor(&self, _root: u32, _dev: i32, _last_id: u64) {}
    pub fn can_replay_snapshot(&self, _roots: &[Vec<u8>], _table: &[u8]) -> bool {
        false
    }
    #[cfg(test)]
    pub fn history(&self) -> Vec<HistoryEntry> {
        Vec::new()
    }
}
pub fn can_replay_snapshot(_roots: &[String], _table: &[u8]) -> bool {
    false
}
