//! Engine status (`findit_status_t` fields, `c.zig:Status`), kept free of the
//! C layout so `findit-ffi` converts it at the boundary.

use std::sync::Arc;

/// `findit_index_state_t`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum IndexState {
    Cold = 0,
    Loading = 1,
    Ready = 2,
    Walking = 3,
    Refreshing = 4,
    Error = 5,
}

impl IndexState {
    pub fn from_u32(v: u32) -> Self {
        match v {
            1 => IndexState::Loading,
            2 => IndexState::Ready,
            3 => IndexState::Walking,
            4 => IndexState::Refreshing,
            5 => IndexState::Error,
            _ => IndexState::Cold,
        }
    }
}

/// `findit_err_t` values the engine reports in `last_error` and as results.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum Err {
    Ok = 0,
    InvalidArg = 1,
    Nomem = 2,
    Io = 3,
    NeedFda = 4,
    Busy = 5,
    Canceled = 6,
    NotFound = 7,
    Unsupported = 8,
    CorruptSnapshot = 9,
}

impl Err {
    pub fn from_u32(v: u32) -> Self {
        match v {
            1 => Err::InvalidArg,
            2 => Err::Nomem,
            3 => Err::Io,
            4 => Err::NeedFda,
            5 => Err::Busy,
            6 => Err::Canceled,
            7 => Err::NotFound,
            8 => Err::Unsupported,
            9 => Err::CorruptSnapshot,
            _ => Err::Ok,
        }
    }
}

pub const MESSAGE_LEN: usize = 160;

/// `findit_status_t` (v1 + v2 + v3 fields).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Status {
    pub state: IndexState,
    pub last_error: Err,
    pub snapshot_gen: u64,
    pub file_count: u32,
    pub pending_live_ops: u32,
    pub pinned_generations: u32,
    pub content_health: u32,
    pub snapshot_bytes: u64,
    pub walk_files_seen: u64,
    pub walk_files_indexed: u64,
    /// NUL-terminated inside the array.
    pub message: [u8; MESSAGE_LEN],
    pub delta_ops: u32,
    pub history_count: u32,
    pub last_fsevent_ms: u64,
    pub compact_count: u64,
    pub launch_mmap_ns: u64,
    pub content_files: u32,
    pub content_pending: u32,
    pub volumes_offline: u32,
    pub repo_count: u32,
}

impl Default for Status {
    fn default() -> Self {
        Self {
            state: IndexState::Cold,
            last_error: Err::Ok,
            snapshot_gen: 0,
            file_count: 0,
            pending_live_ops: 0,
            pinned_generations: 0,
            content_health: 0,
            snapshot_bytes: 0,
            walk_files_seen: 0,
            walk_files_indexed: 0,
            message: [0; MESSAGE_LEN],
            delta_ops: 0,
            history_count: 0,
            last_fsevent_ms: 0,
            compact_count: 0,
            launch_mmap_ns: 0,
            content_files: 0,
            content_pending: 0,
            volumes_offline: 0,
            repo_count: 0,
        }
    }
}

impl Status {
    pub fn message_str(&self) -> &str {
        let end = self
            .message
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(MESSAGE_LEN);
        std::str::from_utf8(&self.message[..end]).unwrap_or("")
    }
}

/// Status callback registered through `findit_engine_new`; fires from the
/// walker thread (`walk.zig:Indexer.progress`). `findit-ffi` wraps the C
/// pointer pair in a closure.
pub type StatusCb = Arc<dyn Fn(&Status) + Send + Sync>;
