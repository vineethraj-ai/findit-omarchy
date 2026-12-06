//! High-value C-ABI safety tests exercised through the public `findit` exports.

use std::ffi::{CStr, CString, c_void};
use std::fs;
use std::mem::MaybeUninit;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::ptr;
use std::time::{Duration, Instant};

use findit::{
    FinditConfig, FinditEngine, FinditErr, FinditFileInfo, FinditFileKind, FinditHit, FinditHits,
    FinditIndexState, FinditStatus, findit_engine_cancel, findit_engine_file_info,
    findit_engine_free, findit_engine_new, findit_engine_record_open, findit_engine_search,
    findit_engine_status, findit_file_info_free, findit_string_free,
};

struct Handle(*mut FinditEngine);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: `self.0` was returned by `findit_engine_new` and is freed once.
        unsafe { findit_engine_free(self.0) };
    }
}

fn create_engine(root: &Path) -> Handle {
    let canonical = fs::canonicalize(root).unwrap();
    let root_c = CString::new(canonical.as_os_str().as_bytes()).unwrap();
    let roots = [root_c.as_ptr()];
    let cfg = FinditConfig {
        roots: roots.as_ptr(),
        root_count: roots.len(),
        max_results: 1000,
        ..FinditConfig::default()
    };
    let mut err = FinditErr::Io;
    // SAFETY: `cfg` and `roots` remain live for construction; `err` is writable.
    let engine = unsafe { findit_engine_new(&cfg, None, ptr::null_mut(), &mut err) };
    assert_eq!(err, FinditErr::Ok);
    assert!(!engine.is_null());
    Handle(engine)
}

fn wait_ready(engine: *mut FinditEngine) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let mut status = FinditStatus::default();
        // SAFETY: `engine` is live and `status` is writable.
        assert_eq!(unsafe { findit_engine_status(engine, &mut status) }, FinditErr::Ok);
        if matches!(status.state, FinditIndexState::Ready | FinditIndexState::Error) {
            assert_eq!(status.state, FinditIndexState::Ready);
            return;
        }
        assert!(Instant::now() < deadline, "engine walk did not become ready");
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[derive(Default)]
struct Collected {
    err: Option<FinditErr>,
    items: Vec<FinditHit>,
    blob: Vec<u8>,
}

impl Collected {
    fn path(&self, idx: usize) -> &[u8] {
        let hit = &self.items[idx];
        &self.blob[hit.path_off as usize..(hit.path_off + hit.path_len) as usize]
    }
}

unsafe extern "C" fn collect_hits(user: *mut c_void, err: FinditErr, hits: *const FinditHits) {
    // SAFETY: Caller passes an exclusive `&mut Collected` valid for the synchronous callback.
    unsafe {
        let out = &mut *user.cast::<Collected>();
        out.err = Some(err);
        if let Some(hits) = hits.as_ref() {
            if hits.count > 0 {
                out.items = std::slice::from_raw_parts(hits.items, hits.count).to_vec();
            }
            if hits.path_blob_len > 0 {
                out.blob =
                    std::slice::from_raw_parts(hits.path_blob.cast::<u8>(), hits.path_blob_len)
                        .to_vec();
            }
        }
    }
}

fn search(engine: *mut FinditEngine, query: &[u8]) -> Collected {
    let mut collected = Collected::default();
    let ptr = if query.is_empty() {
        ptr::null()
    } else {
        query.as_ptr().cast()
    };
    // SAFETY: `engine` is live, `query` is readable, and `collected` lives through the call.
    let rc = unsafe {
        findit_engine_search(
            engine,
            1,
            ptr,
            query.len(),
            Some(collect_hits),
            (&mut collected as *mut Collected).cast(),
        )
    };
    assert_eq!(rc, FinditErr::Ok);
    assert_eq!(collected.err, Some(FinditErr::Ok));
    collected
}

#[test]
fn c_abi_findit_engine_free_while_walking_large_tree_5k_files() {
    let tmp = tempfile::tempdir().unwrap();
    for d in 0..50 {
        let dir = tmp.path().join(format!("d_{d}"));
        fs::create_dir(&dir).unwrap();
        for f in 0..100 {
            fs::write(dir.join(format!("file_{f}.txt")), b"").unwrap();
        }
    }
    let handle = create_engine(tmp.path());
    drop(handle);
}

#[test]
fn c_abi_invalid_arguments_and_null_safety() {
    // SAFETY: NULL / invalid pointers are explicitly rejected by the ABI boundary.
    unsafe {
        let mut err = FinditErr::Ok;
        assert!(findit_engine_new(ptr::null(), None, ptr::null_mut(), &mut err).is_null());
        assert_eq!(err, FinditErr::InvalidArg);

        assert!(
            findit_engine_new(&FinditConfig::default(), None, ptr::null_mut(), &mut err).is_null()
        );
        assert_eq!(err, FinditErr::InvalidArg);

        let mut status = FinditStatus::default();
        assert_eq!(
            findit_engine_status(ptr::null_mut(), &mut status),
            FinditErr::InvalidArg
        );
        assert_eq!(
            findit_engine_search(ptr::null_mut(), 1, ptr::null(), 0, None, ptr::null_mut()),
            FinditErr::InvalidArg
        );
        assert_eq!(
            findit_engine_file_info(ptr::null_mut(), 1, ptr::null_mut()),
            FinditErr::InvalidArg
        );
        assert_eq!(
            findit_engine_record_open(ptr::null_mut(), ptr::null(), 0),
            FinditErr::InvalidArg
        );
        findit_engine_cancel(ptr::null_mut(), 0);
        findit_engine_free(ptr::null_mut());
        findit_string_free(ptr::null_mut());
        findit_file_info_free(ptr::null_mut());
    }
}

#[test]
fn paths_hostile_names_round_trip_byte_exact_through_c_abi() {
    let tmp = tempfile::tempdir().unwrap();
    let long = format!("{}.txt", "a".repeat(251));
    let deep = format!(
        "{}deep leaf.txt",
        (1..=60).map(|i| format!("lvl{i:02}/")).collect::<String>()
    );
    let names = [
        "spaces/file with spaces.txt",
        "spaces/ leading space.md",
        &long,
        &deep,
        "nfc/café.txt",
        "nfd/cafe\u{0301}.txt",
        "emoji/🚀 launch 🎉.txt",
        "emoji/👨\u{200d}👩\u{200d}👧\u{200d}👦 family.md",
        "dots/trailing...",
        "dots/ends.with.dot.",
        "dash/-dash-first.txt",
        "dash/--double-dash.md",
        "dash/-",
        "bang/!not-negated.txt",
    ];
    let mut expected_paths = Vec::with_capacity(names.len());
    for name in names {
        let path = tmp.path().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"").unwrap();
        expected_paths.push(
            fs::canonicalize(path)
                .unwrap()
                .as_os_str()
                .as_bytes()
                .to_vec(),
        );
    }

    let handle = create_engine(tmp.path());
    wait_ready(handle.0);

    let all = search(handle.0, b"is:file");
    let mut ids = Vec::with_capacity(expected_paths.len());
    for expected in &expected_paths {
        let idx = (0..all.items.len())
            .find(|&i| all.path(i) == expected.as_slice())
            .unwrap_or_else(|| {
                panic!(
                    "hostile path missing from C ABI search: {:?}",
                    String::from_utf8_lossy(expected)
                )
            });
        let file_id = all.items[idx].file_id;
        assert_ne!(file_id, 0);

        let mut info = MaybeUninit::<FinditFileInfo>::uninit();
        // SAFETY: `handle.0` is live and `info` points to writable output storage.
        unsafe {
            assert_eq!(
                findit_engine_file_info(handle.0, file_id, info.as_mut_ptr()),
                FinditErr::Ok
            );
            let mut info = info.assume_init();
            assert_eq!(info.file_id, file_id);
            assert_eq!(info.kind, FinditFileKind::File as u32);
            assert_eq!(CStr::from_ptr(info.path).to_bytes(), expected.as_slice());
            findit_file_info_free(&mut info);
            assert!(info.path.is_null());
        }
        ids.push(file_id);
    }
    assert_ne!(ids[4], ids[5], "NFC and NFD entries must retain distinct IDs");
}
