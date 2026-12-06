//! `engine/src/env.zig`: environment lookups the engine honours
//! (`HOME`, `FINDIT_WALK_WORKERS`).

/// Returns the variable as bytes, or `None` when unset.
pub fn get(name: &str) -> Option<Vec<u8>> {
    use std::os::unix::ffi::OsStringExt;
    std::env::var_os(name).map(|v| v.into_vec())
}

/// `FINDIT_WALK_WORKERS` parsed like `walk.zig` (trimmed, `0`/garbage → default).
pub fn walk_workers_override() -> Option<usize> {
    let raw = get("FINDIT_WALK_WORKERS")?;
    let s = std::str::from_utf8(&raw).ok()?.trim();
    let n: usize = s.parse().ok()?;
    if n == 0 { None } else { Some(n) }
}
