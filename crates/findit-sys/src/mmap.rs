//! Read-only `mmap` snapshot loader (`engine/src/snapshot.zig`).
//!
//! Uses `memmap2::Mmap` (`PROT_READ` / `MAP_PRIVATE`) and verifies header +
//! payload checksum via streaming `read()` before mapping so the mapping stays lazy.

use std::fs::File;
use std::path::Path;
use std::sync::Arc;

use findit_core::snapshot::{self, Loaded, SnapshotBytes, SnapshotError, View};
use memmap2::Mmap;

pub struct MappedSnapshot {
    mmap: Mmap,
}

impl AsRef<[u8]> for MappedSnapshot {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        &self.mmap
    }
}

impl SnapshotBytes for MappedSnapshot {}

/// Maps `file` read-only (`PROT_READ | MAP_PRIVATE`).
pub fn map_read_only(file: &File) -> Result<MappedSnapshot, SnapshotError> {
    // SAFETY: `file` is an open snapshot file; `Mmap::map` creates a private
    // read-only copy-on-write mapping (`PROT_READ, MAP_PRIVATE`).
    let mmap = unsafe { Mmap::map(file) }.map_err(|_| SnapshotError::CorruptSnapshot)?;
    Ok(MappedSnapshot { mmap })
}

/// Opens `path`, optionally verifies header + payload checksum via `read()`,
/// and maps the file as `Arc<dyn SnapshotBytes>`.
pub fn map_file_bytes(path: &Path, verify: bool) -> Result<Arc<dyn SnapshotBytes>, SnapshotError> {
    let file = File::open(path)?;
    if verify {
        snapshot::verify_file_stream(&file)?;
    } else {
        let meta = file
            .metadata()
            .map_err(|_| SnapshotError::CorruptSnapshot)?;
        if meta.len() < snapshot::HEADER_SIZE as u64 {
            return Err(SnapshotError::CorruptSnapshot);
        }
    }
    let mapped = map_read_only(&file)?;
    Ok(Arc::new(mapped))
}

/// Verifies (header + checksum via `read()`) and maps one snapshot file into a `View`.
pub fn map_verified(path: &Path) -> Result<View, SnapshotError> {
    let backing = map_file_bytes(path, true)?;
    snapshot::parse_bytes(backing, false)
}

/// Helper REMAP: open the primary only, preserving errors for its line protocol.
pub fn map_verified_io(path: &Path) -> Result<View, snapshot::VerifyError> {
    let file = File::open(path).map_err(snapshot::VerifyError::Io)?;
    snapshot::verify_file_stream_io(&file)?;
    // SAFETY: the opened snapshot inode is immutable: writers publish with
    // atomic rename, never truncate an existing mapping. The Arc owns its map.
    let mmap = unsafe { Mmap::map(&file) }.map_err(snapshot::VerifyError::Io)?;
    let backing: Arc<dyn SnapshotBytes> = Arc::new(MappedSnapshot { mmap });
    snapshot::parse_bytes(backing, false).map_err(|_| snapshot::VerifyError::CorruptSnapshot)
}

/// Maps one file after checking its header; `verify` also streams the payload through xxh64.
pub fn map_file(path: &Path, verify: bool) -> Result<View, SnapshotError> {
    let backing = map_file_bytes(path, verify)?;
    snapshot::parse_bytes(backing, false)
}

/// Maps `<dir>/snapshot.fndt` (or `.bak`), deleting a corrupt main file and falling back to `.bak`.
pub fn load(dir: &Path) -> Result<Loaded, SnapshotError> {
    snapshot::load_with(dir, map_file_bytes)
}

/// Read-only `<dir>/snapshot.fndt` (then `.bak`) that never deletes anything
/// (`engine.zig:loadReadOnly`). Used by read-only engines, the CLI, and the helper.
pub fn load_read_only(dir: &Path) -> Result<Loaded, SnapshotError> {
    snapshot::load_read_only_with(dir, map_file_bytes)
}
