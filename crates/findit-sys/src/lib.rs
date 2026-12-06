//! OS-specific implementations and unsafe system boundary.

pub mod canonical;
#[cfg(target_os = "macos")]
pub mod directory;
#[cfg(target_os = "macos")]
pub mod fsevents;
#[cfg(target_os = "linux")]
#[path = "inotify.rs"]
pub mod fsevents;
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
#[path = "fsevents_stub.rs"]
pub mod fsevents;
mod fsevents_common;
pub mod helper;
pub mod lock;
pub mod longpath;
pub mod mmap;
#[cfg(unix)]
pub mod peer;
mod plist;
pub mod provenance;
#[cfg(unix)]
pub mod signals;
pub mod tags;
pub mod terminal;
pub mod thread;
pub mod volumes;
pub mod xattr;

/// Returns the local UTC offset in seconds (`tm_gmtoff`) for `now_s` via `localtime_r`,
/// matching `engine/src/query.zig:Local.init`.
pub fn local_gmtoff_s(now_s: i64) -> i64 {
    #[cfg(unix)]
    {
        let timep = now_s as libc::time_t;
        // SAFETY: `tm` is a plain-old-data C struct initialized to zero before `localtime_r`.
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        // SAFETY: `timep` and `tm` are valid pointers on the caller's stack.
        let res = unsafe { libc::localtime_r(&timep, &mut tm) };
        if !res.is_null() {
            return tm.tm_gmtoff;
        }
        0
    }
    #[cfg(not(unix))]
    {
        let _ = now_s;
        0
    }
}
