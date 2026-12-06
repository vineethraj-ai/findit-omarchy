use findit_core::{
    index::{Index, Kind},
    snapshot::{self, SnapshotError},
};
use findit_sys::mmap;
use std::fs;

fn current() -> Vec<u8> {
    let mut index = Index::new();
    index.add_record(0, b"/fixture", Kind::Dir, 0, 0, 0);
    snapshot::build(&index, 17, b"", b"", b"")
}
fn newer() -> Vec<u8> {
    let mut bytes = current();
    bytes[4..8].copy_from_slice(&(snapshot::VERSION + 1).to_le_bytes());
    bytes
}
#[test]
fn writable_loader_preserves_newer_primary_and_falls_back() {
    let temp = tempfile::tempdir().unwrap();
    let future = newer();
    fs::write(temp.path().join(snapshot::FILE_NAME), &future).unwrap();
    fs::write(temp.path().join(snapshot::BAK_NAME), current()).unwrap();
    fs::write(temp.path().join("snapshot.fndt.newer"), b"older saved copy").unwrap();
    let loaded = mmap::load(temp.path()).unwrap();
    assert!(loaded.from_backup);
    assert_eq!(loaded.view.r#gen, 17);
    assert_eq!(
        fs::read(temp.path().join("snapshot.fndt.newer")).unwrap(),
        future
    );
    assert!(!temp.path().join(snapshot::FILE_NAME).exists());
}
#[test]
fn readonly_loader_treats_newer_as_absent_without_mutation() {
    let temp = tempfile::tempdir().unwrap();
    let future = newer();
    fs::write(temp.path().join(snapshot::FILE_NAME), &future).unwrap();
    assert!(matches!(
        mmap::load_read_only(temp.path()),
        Err(SnapshotError::NotFound)
    ));
    assert_eq!(
        fs::read(temp.path().join(snapshot::FILE_NAME)).unwrap(),
        future
    );
    assert!(!temp.path().join("snapshot.fndt.newer").exists());
    fs::write(temp.path().join(snapshot::BAK_NAME), current()).unwrap();
    assert!(mmap::load_read_only(temp.path()).unwrap().from_backup);
}
#[test]
fn newer_backup_is_saved_and_older_format_keeps_corruption_policy() {
    let temp = tempfile::tempdir().unwrap();
    let future = newer();
    let mut old = current();
    old[4..8].copy_from_slice(&(snapshot::VERSION - 1).to_le_bytes());
    fs::write(temp.path().join(snapshot::FILE_NAME), old).unwrap();
    fs::write(temp.path().join(snapshot::BAK_NAME), &future).unwrap();
    assert!(matches!(
        mmap::load(temp.path()),
        Err(SnapshotError::CorruptSnapshot)
    ));
    assert!(!temp.path().join(snapshot::FILE_NAME).exists());
    assert_eq!(
        fs::read(temp.path().join(format!("{}.newer", snapshot::BAK_NAME))).unwrap(),
        future
    );
}

#[test]
fn future_short_header_is_preserved_without_interpreting_v5_layout() {
    let temp = tempfile::tempdir().unwrap();
    let bytes = newer()[..8].to_vec();
    assert_eq!(
        snapshot::Header::decode(&bytes).err(),
        Some(SnapshotError::NewerVersion)
    );
    fs::write(temp.path().join(snapshot::FILE_NAME), &bytes).unwrap();
    assert!(matches!(
        mmap::load(temp.path()),
        Err(SnapshotError::NotFound)
    ));
    assert_eq!(
        fs::read(temp.path().join("snapshot.fndt.newer")).unwrap(),
        bytes
    );
}

#[test]
fn failed_preservation_does_not_delete_the_newer_snapshot() {
    let temp = tempfile::tempdir().unwrap();
    let bytes = newer();
    fs::write(temp.path().join(snapshot::FILE_NAME), &bytes).unwrap();
    fs::create_dir(temp.path().join("snapshot.fndt.newer")).unwrap();
    assert!(matches!(mmap::load(temp.path()), Err(SnapshotError::Io)));
    assert_eq!(
        fs::read(temp.path().join(snapshot::FILE_NAME)).unwrap(),
        bytes
    );
}
