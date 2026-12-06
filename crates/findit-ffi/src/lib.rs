//! C ABI v5 boundary matching `include/findit.h`.
//!
//! `findit-ffi` emits `libfindit.a`. Handles own one leaked `Arc<Engine>`;
//! each call temporarily retains it. Callers must not start calls after free
//! begins. Free stops and joins the engine's background workers.
//! Returned strings transfer a `CString` allocation to the caller. Search
//! buffers remain engine-owned and are valid only during the synchronous
//! callback. Every export catches Rust panics, logs them, and reports IO.

use std::ffi::{CStr, CString, c_char, c_float, c_int, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr;
use std::sync::Arc;

use findit_engine::{Engine, EngineError, Options};
use findit_engine::{log, search, status, volumes};
use findit_store::semantic;

#[repr(C)]
pub struct FinditEngine {
    _private: [u8; 0],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinditErr {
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

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinditIndexState {
    Cold = 0,
    Loading = 1,
    Ready = 2,
    Walking = 3,
    Refreshing = 4,
    Error = 5,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinditFileKind {
    Unknown = 0,
    File = 1,
    Dir = 2,
    Symlink = 3,
    Package = 4,
}

pub const FINDIT_FLAG_HIDDEN: u32 = 1 << 0;
pub const FINDIT_FLAG_DATALESS: u32 = 1 << 1;
pub const FINDIT_FLAG_UNREADABLE: u32 = 1 << 2;
pub const FINDIT_FLAG_ALIAS: u32 = 1 << 3;
pub const FINDIT_FLAG_OFFLINE: u32 = 1 << 4;

pub const FINDIT_HIT_BASENAME_MATCH: u16 = 1 << 0;
pub const FINDIT_HIT_PATH_MATCH: u16 = 1 << 1;
pub const FINDIT_HIT_RECENT: u16 = 1 << 2;
pub const FINDIT_HIT_ACRONYM: u16 = 1 << 3;
pub const FINDIT_HIT_DELETED: u16 = 1 << 4;
pub const FINDIT_HIT_RENAMED: u16 = 1 << 5;
pub const FINDIT_HIT_CONTENT: u16 = 1 << 6;
pub const FINDIT_HIT_REPO_ACTIVE: u16 = 1 << 7;

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FinditSpan {
    pub atom: u16,
    pub field: u16,
    pub start: u16,
    pub len: u16,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct FinditConfig {
    pub app_support_dir: *const c_char,
    pub roots: *const *const c_char,
    pub root_count: usize,
    pub exclude_names: *const *const c_char,
    pub exclude_name_count: usize,
    pub exclude_paths: *const *const c_char,
    pub exclude_path_count: usize,
    pub index_applications: bool,
    pub index_hidden_files: bool,
    pub max_results: u32,
    pub shortlist_max: u32,
    pub use_frizbee: bool,
    // v2
    pub index_entire_disk: bool,
    pub ignore_file: *const c_char,
    pub persist: bool,
    pub bookmark_names: *const *const c_char,
    pub bookmark_paths: *const *const c_char,
    pub bookmark_count: usize,
    // v3
    pub index_content: bool,
    pub content_max_bytes: u64,
    pub keep_offline_volumes: bool,
    // v4
    pub include_exts: *const *const c_char,
    pub include_ext_count: usize,
    pub exclude_exts: *const *const c_char,
    pub exclude_ext_count: usize,
    // v5
    pub index_tags: bool,
    pub index_semantic: bool,
    pub external_content: bool,
}

impl Default for FinditConfig {
    fn default() -> Self {
        Self {
            app_support_dir: std::ptr::null(),
            roots: std::ptr::null(),
            root_count: 0,
            exclude_names: std::ptr::null(),
            exclude_name_count: 0,
            exclude_paths: std::ptr::null(),
            exclude_path_count: 0,
            index_applications: false,
            index_hidden_files: false,
            max_results: 0,
            shortlist_max: 0,
            use_frizbee: false,
            index_entire_disk: false,
            ignore_file: std::ptr::null(),
            persist: false,
            bookmark_names: std::ptr::null(),
            bookmark_paths: std::ptr::null(),
            bookmark_count: 0,
            index_content: false,
            content_max_bytes: 0,
            keep_offline_volumes: false,
            include_exts: std::ptr::null(),
            include_ext_count: 0,
            exclude_exts: std::ptr::null(),
            exclude_ext_count: 0,
            index_tags: true,
            index_semantic: false,
            external_content: false,
        }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct FinditStatus {
    pub state: FinditIndexState,
    pub last_error: FinditErr,
    pub snapshot_gen: u64,
    pub file_count: u32,
    pub pending_live_ops: u32,
    pub pinned_generations: u32,
    pub content_health: u32,
    pub snapshot_bytes: u64,
    pub walk_files_seen: u64,
    pub walk_files_indexed: u64,
    pub message: [c_char; 160],
    // v2
    pub delta_ops: u32,
    pub history_count: u32,
    pub last_fsevent_ms: u64,
    pub compact_count: u64,
    pub launch_mmap_ns: u64,
    // v3
    pub content_files: u32,
    pub content_pending: u32,
    pub volumes_offline: u32,
    pub repo_count: u32,
}

impl Default for FinditStatus {
    fn default() -> Self {
        Self {
            state: FinditIndexState::Cold,
            last_error: FinditErr::Ok,
            snapshot_gen: 0,
            file_count: 0,
            pending_live_ops: 0,
            pinned_generations: 0,
            content_health: 0,
            snapshot_bytes: 0,
            walk_files_seen: 0,
            walk_files_indexed: 0,
            message: [0; 160],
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

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct FinditHit {
    pub file_id: u32,
    pub score: u16,
    pub flags: u16,
    pub path_off: u32,
    pub path_len: u32,
    pub basename_off: u32,
    pub basename_len: u32,
    pub size: u64,
    pub mtime_ns: i64,
    pub kind: u32,
    pub file_flags: u32,
    // v2
    pub match_mask: u32,
    pub spans_off: u32,
    pub spans_len: u32,
    pub repo_id: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct FinditHits {
    pub items: *mut FinditHit,
    pub count: usize,
    pub path_blob: *mut c_char,
    pub path_blob_len: usize,
    pub query_id: u64,
    pub snapshot_gen: u64,
    pub elapsed_ns: u64,
    // v2
    pub spans: *mut FinditSpan,
    pub spans_count: usize,
    pub candidates: u32,
    pub scored: u32,
    pub atom_count: u32,
    pub filter_error: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct FinditFileInfo {
    pub file_id: u32,
    pub kind: u32,
    pub file_flags: u32,
    pub size: u64,
    pub mtime_ns: i64,
    pub inode: u64,
    pub path: *mut c_char,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinditLogLevel {
    Error = 0,
    Warn = 1,
    Info = 2,
    Debug = 3,
}

pub type FinditSearchCb =
    Option<unsafe extern "C" fn(user: *mut c_void, err: FinditErr, hits: *const FinditHits)>;
pub type FinditStatusCb =
    Option<unsafe extern "C" fn(user: *mut c_void, status: *const FinditStatus)>;
pub type FinditLogCb =
    Option<unsafe extern "C" fn(user: *mut c_void, level: FinditLogLevel, msg: *const c_char)>;
pub type FinditEmbedCb = Option<
    unsafe extern "C" fn(
        user: *mut c_void,
        text: *const c_char,
        text_len: usize,
        out: *mut c_float,
        dim: usize,
    ) -> c_int,
>;

fn engine_error(error: EngineError) -> FinditErr {
    match error {
        EngineError::InvalidArg => FinditErr::InvalidArg,
        EngineError::Nomem => FinditErr::Nomem,
        // abi.zig intentionally reports all other create/config failures as IO,
        // including IndexInUse, NoSnapshot, and CorruptSnapshot.
        _ => FinditErr::Io,
    }
}

fn status_error(error: status::Err) -> FinditErr {
    match error {
        status::Err::Ok => FinditErr::Ok,
        status::Err::InvalidArg => FinditErr::InvalidArg,
        status::Err::Nomem => FinditErr::Nomem,
        status::Err::Io => FinditErr::Io,
        status::Err::NeedFda => FinditErr::NeedFda,
        status::Err::Busy => FinditErr::Busy,
        status::Err::Canceled => FinditErr::Canceled,
        status::Err::NotFound => FinditErr::NotFound,
        status::Err::Unsupported => FinditErr::Unsupported,
        status::Err::CorruptSnapshot => FinditErr::CorruptSnapshot,
    }
}

fn status_to_c(value: &status::Status) -> FinditStatus {
    FinditStatus {
        state: match value.state {
            status::IndexState::Cold => FinditIndexState::Cold,
            status::IndexState::Loading => FinditIndexState::Loading,
            status::IndexState::Ready => FinditIndexState::Ready,
            status::IndexState::Walking => FinditIndexState::Walking,
            status::IndexState::Refreshing => FinditIndexState::Refreshing,
            status::IndexState::Error => FinditIndexState::Error,
        },
        last_error: status_error(value.last_error),
        snapshot_gen: value.snapshot_gen,
        file_count: value.file_count,
        pending_live_ops: value.pending_live_ops,
        pinned_generations: value.pinned_generations,
        content_health: value.content_health,
        snapshot_bytes: value.snapshot_bytes,
        walk_files_seen: value.walk_files_seen,
        walk_files_indexed: value.walk_files_indexed,
        message: value.message.map(|byte| byte as c_char),
        delta_ops: value.delta_ops,
        history_count: value.history_count,
        last_fsevent_ms: value.last_fsevent_ms,
        compact_count: value.compact_count,
        launch_mmap_ns: value.launch_mmap_ns,
        content_files: value.content_files,
        content_pending: value.content_pending,
        volumes_offline: value.volumes_offline,
        repo_count: value.repo_count,
    }
}

#[cfg(test)]
thread_local! {
    static PANIC_EXPORT: std::cell::Cell<Option<&'static str>> = const {
        std::cell::Cell::new(None)
    };
}

fn boundary<T>(
    name: &'static str,
    operation: impl FnOnce() -> Result<T, FinditErr>,
) -> Result<T, FinditErr> {
    match catch_unwind(AssertUnwindSafe(|| {
        #[cfg(test)]
        PANIC_EXPORT.with(|injection| {
            if injection.get() == Some(name) {
                injection.set(None);
                panic!("injected FFI panic");
            }
        });
        operation()
    })) {
        Ok(result) => result,
        Err(_) => {
            // A Rust sink can itself panic; never let panic reporting unwind
            // across the C boundary either.
            let _ = catch_unwind(AssertUnwindSafe(|| {
                log::log(log::Level::Error, format_args!("{name} panicked"));
            }));
            Err(FinditErr::Io)
        }
    }
}

fn error_boundary(
    name: &'static str,
    operation: impl FnOnce() -> Result<(), FinditErr>,
) -> FinditErr {
    boundary(name, operation).err().unwrap_or(FinditErr::Ok)
}

// All pointer-taking exports share the header's ownership and lifetime contract.
macro_rules! export {
    (fn $name:ident($($arg:ident: $ty:ty),* $(,)?) $(-> $ret:ty)? $body:block) => {
        /// # Safety
        /// Non-NULL pointers must address the declared readable/writable C
        /// objects for the duration of the call. Engines must be live handles
        /// returned by `findit_engine_new`. Callbacks and their user pointers
        /// must remain valid until unregistered or the engine is freed, and
        /// must not unwind. Free only allocations returned by this library.
        // SAFETY: Unique ABI names.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name($($arg: $ty),*) $(-> $ret)? $body
    };
}

unsafe fn engine_arc(raw: *mut FinditEngine) -> Result<Arc<Engine>, FinditErr> {
    if raw.is_null() {
        return Err(FinditErr::InvalidArg);
    }
    let raw = raw.cast::<Engine>();
    // SAFETY: The caller retains the original leaked Arc until free begins.
    // Increment first, then reconstruct only this call's temporary ownership.
    unsafe {
        Arc::increment_strong_count(raw);
        Ok(Arc::from_raw(raw))
    }
}

/// Raw byte slice from (ptr, len). Zig's ABI never validates UTF-8: queries
/// and paths are bytes (`abi.zig`), so invalid sequences flow through.
unsafe fn raw_bytes<'a>(raw: *const c_char, len: usize) -> Result<&'a [u8], FinditErr> {
    if len == 0 {
        return Ok(&[]);
    }
    if raw.is_null() || len > isize::MAX as usize {
        return Err(FinditErr::InvalidArg);
    }
    // SAFETY: The C caller promises len readable bytes; NULL/oversize rejected.
    Ok(unsafe { std::slice::from_raw_parts(raw.cast::<u8>(), len) })
}

unsafe fn optional_cstr<'a>(raw: *const c_char) -> Result<Option<&'a [u8]>, FinditErr> {
    if raw.is_null() {
        return Ok(None);
    }
    // SAFETY: Non-NULL strings in the C header are readable and NUL-terminated.
    Ok(Some(unsafe { CStr::from_ptr(raw) }.to_bytes()))
}

unsafe fn cstr_array(raw: *const *const c_char, count: usize) -> Result<Vec<Vec<u8>>, FinditErr> {
    if raw.is_null() || count == 0 {
        return Ok(Vec::new());
    }
    if count > isize::MAX as usize / std::mem::size_of::<*const c_char>() {
        return Err(FinditErr::InvalidArg);
    }
    // SAFETY: The caller supplies count readable pointers when raw is non-NULL.
    let values = unsafe { std::slice::from_raw_parts(raw, count) };
    let mut result = Vec::new();
    result.try_reserve(count).map_err(|_| FinditErr::Nomem)?;
    for &value in values {
        // SAFETY: Each non-NULL element is a NUL-terminated C string.
        if let Some(bytes) = unsafe { optional_cstr(value)? } {
            result.push(bytes.to_vec());
        }
    }
    Ok(result)
}

unsafe fn options_from_config(
    config: *const FinditConfig,
    status_cb: Option<status::StatusCb>,
) -> Result<Options, FinditErr> {
    // SAFETY: A non-NULL config points to the complete frozen v5 structure.
    let cfg = unsafe { config.as_ref() }.ok_or(FinditErr::InvalidArg)?;
    // SAFETY: Strings and pointer arrays are borrowed only while config lives.
    unsafe {
        let roots = cstr_array(cfg.roots, cfg.root_count)?;
        if roots.is_empty() {
            return Err(FinditErr::InvalidArg);
        }
        Ok(Options {
            roots,
            exclude_names: cstr_array(cfg.exclude_names, cfg.exclude_name_count)?,
            exclude_paths: cstr_array(cfg.exclude_paths, cfg.exclude_path_count)?,
            include_exts: cstr_array(cfg.include_exts, cfg.include_ext_count)?,
            exclude_exts: cstr_array(cfg.exclude_exts, cfg.exclude_ext_count)?,
            index_hidden_files: cfg.index_hidden_files,
            max_results: cfg.max_results,
            shortlist_max: cfg.shortlist_max,
            status_cb,
            persist: cfg.persist,
            app_support_dir: optional_cstr(cfg.app_support_dir)?.map(<[u8]>::to_vec),
            index_entire_disk: cfg.index_entire_disk,
            ignore_file: optional_cstr(cfg.ignore_file)?.map(<[u8]>::to_vec),
            bookmark_names: cstr_array(cfg.bookmark_names, cfg.bookmark_count)?,
            bookmark_paths: cstr_array(cfg.bookmark_paths, cfg.bookmark_count)?,
            index_content: cfg.index_content,
            content_max_bytes: cfg.content_max_bytes,
            keep_offline_volumes: cfg.keep_offline_volumes,
            index_tags: cfg.index_tags,
            index_semantic: cfg.index_semantic,
            external_content: cfg.external_content,
            ..Options::default()
        })
    }
}

fn status_callback(callback: FinditStatusCb, user: *mut c_void) -> Option<status::StatusCb> {
    let callback = callback?;
    let user = user as usize;
    Some(Arc::new(move |value| {
        let value = status_to_c(value);
        // SAFETY: The host keeps callback/user valid until engine_free joins
        // the walker; the stack status is borrowed for this callback only.
        unsafe { callback(user as *mut c_void, &value) };
    }))
}

fn owned_cstr(bytes: Vec<u8>) -> Result<*mut c_char, FinditErr> {
    CString::new(bytes)
        .map(CString::into_raw)
        .map_err(|_| FinditErr::Io)
}

fn file_info_to_c(info: findit_engine::engine::FileInfo) -> Result<FinditFileInfo, FinditErr> {
    Ok(FinditFileInfo {
        file_id: info.id,
        kind: info.kind as u32,
        file_flags: info.flags,
        size: info.size,
        mtime_ns: info.mtime_ns,
        inode: info.inode,
        path: owned_cstr(info.path)?,
    })
}

// Search hits/spans are repr(C) in both crates. Assert every offset as well as
// size/alignment so handing the original vectors to C never requires a copy.
macro_rules! same_layout {
    ($left:ty, $right:ty, $($field:ident),+ $(,)?) => {
        const _: () = {
            assert!(std::mem::size_of::<$left>() == std::mem::size_of::<$right>());
            assert!(std::mem::align_of::<$left>() == std::mem::align_of::<$right>());
            $(assert!(std::mem::offset_of!($left, $field) == std::mem::offset_of!($right, $field));)+
        };
    };
}

same_layout!(
    findit_engine::Hit,
    FinditHit,
    file_id,
    score,
    flags,
    path_off,
    path_len,
    basename_off,
    basename_len,
    size,
    mtime_ns,
    kind,
    file_flags,
    match_mask,
    spans_off,
    spans_len,
    repo_id,
);
same_layout!(findit_engine::Span, FinditSpan, atom, field, start, len);

fn nullable_data<T>(values: &mut [T]) -> *mut T {
    if values.is_empty() {
        ptr::null_mut()
    } else {
        values.as_mut_ptr()
    }
}

export! {
    fn findit_engine_new(
        config: *const FinditConfig,
        status_cb: FinditStatusCb,
        status_user: *mut c_void,
        out_err: *mut FinditErr,
    ) -> *mut FinditEngine {
        let result = boundary("findit_engine_new", || {
            let callback = status_callback(status_cb, status_user);
            // SAFETY: Config is borrowed for this call and copied into Options.
            let options = unsafe { options_from_config(config, callback)? };
            let engine = Engine::create(options).map_err(|error| {
                log::log(log::Level::Error, format_args!("findit_engine_new failed: {error:?}"));
                engine_error(error)
            })?;
            Ok(Arc::into_raw(engine).cast_mut().cast::<FinditEngine>())
        });
        let (engine, error) = match result {
            Ok(engine) => (engine, FinditErr::Ok),
            Err(error) => (ptr::null_mut(), error),
        };
        if !out_err.is_null() {
            // SAFETY: Optional out_err points to writable enum storage.
            unsafe { out_err.write(error) };
        }
        engine
    }
}

export! {
    fn findit_engine_free(engine: *mut FinditEngine) {
        let _ = boundary("findit_engine_free", || {
            if !engine.is_null() {
                // SAFETY: Free consumes exactly the Arc leaked by engine_new.
                let engine = unsafe { Arc::from_raw(engine.cast::<Engine>()) };
                engine.destroy();
            }
            Ok(())
        });
    }
}

export! {
    fn findit_engine_status(engine: *mut FinditEngine, out: *mut FinditStatus) -> FinditErr {
        error_boundary("findit_engine_status", || {
            // SAFETY: The live handle is temporarily retained during the call.
            let engine = unsafe { engine_arc(engine)? };
            if out.is_null() {
                return Err(FinditErr::InvalidArg);
            }
            let mut value = engine.status();
            value.last_fsevent_ms = value.last_fsevent_ms.max(engine.watcher.last_event_ms());
            value.history_count = engine.history.count();
            {
                let shared = engine.shared.lock().unwrap();
                value.repo_count = shared.repo.count();
                value.volumes_offline = volumes::offline_count(&shared);
            }
            // SAFETY: out is writable storage; it need not be initialized.
            unsafe { out.write(status_to_c(&value)) };
            Ok(())
        })
    }
}

export! {
    fn findit_engine_search(
        engine: *mut FinditEngine,
        query_id: u64,
        query: *const c_char,
        query_len: usize,
        cb: FinditSearchCb,
        user: *mut c_void,
    ) -> FinditErr {
        let result = boundary("findit_engine_search", || {
            // SAFETY: The engine and query obey the borrowed C input contract.
            let engine = unsafe { engine_arc(engine)? };
            let callback = cb.ok_or(FinditErr::InvalidArg)?;
            // SAFETY: NULL represents an empty query only when query_len is 0.
            let query = unsafe { raw_bytes(query, query_len)? };
            let mut result = match engine.query_with_id(query, query_id) {
                Ok(result) => result,
                Err(_) => {
                    // SAFETY: The validated callback/user follow the same
                    // synchronous contract; canceled searches expose no hits.
                    unsafe { callback(user, FinditErr::Canceled, ptr::null()) };
                    return Err(FinditErr::Canceled);
                }
            };
            let hits = FinditHits {
                items: nullable_data(&mut result.items).cast::<FinditHit>(),
                count: result.items.len(),
                path_blob: nullable_data(&mut result.path_blob).cast::<c_char>(),
                path_blob_len: result.path_blob.len(),
                query_id,
                snapshot_gen: result.snapshot_gen,
                elapsed_ns: result.elapsed_ns,
                spans: nullable_data(&mut result.spans).cast::<FinditSpan>(),
                spans_count: result.spans.len(),
                candidates: result.candidates.min(u32::MAX as usize) as u32,
                scored: result.scored.min(u32::MAX as usize) as u32,
                atom_count: result.atom_count,
                filter_error: result.filter_error,
            };
            // SAFETY: All backing vectors remain owned by result until the
            // synchronous callback returns. Their repr(C) layouts match above.
            unsafe { callback(user, FinditErr::Ok, &hits) };
            Ok(())
        });
        result.err().unwrap_or(FinditErr::Ok)
    }
}

export! {
    fn findit_engine_cancel(engine: *mut FinditEngine, query_id: u64) {
        let _ = boundary("findit_engine_cancel", || {
            // SAFETY: A valid borrowed handle is retained during this atomic
            // update; engine_arc rejects NULL before dereferencing it.
            let engine = unsafe { engine_arc(engine)? };
            engine.cancel(query_id);
            Ok(())
        });
    }
}

export! {
    fn findit_engine_file_info(
        engine: *mut FinditEngine,
        file_id: u32,
        out: *mut FinditFileInfo,
    ) -> FinditErr {
        error_boundary("findit_engine_file_info", || {
            // SAFETY: A live handle is retained for this operation.
            let engine = unsafe { engine_arc(engine)? };
            if out.is_null() {
                return Err(FinditErr::InvalidArg);
            }
            let info = engine.file_info(file_id).ok_or(FinditErr::NotFound)?;
            let info = file_info_to_c(info)?;
            // SAFETY: out is writable, possibly uninitialized C storage.
            unsafe { out.write(info) };
            Ok(())
        })
    }
}

export! {
    fn findit_engine_record_open(
        engine: *mut FinditEngine,
        path: *const c_char,
        path_len: usize,
    ) -> FinditErr {
        error_boundary("findit_engine_record_open", || {
            // SAFETY: Temporarily retain the caller's engine.
            let engine = unsafe { engine_arc(engine)? };
            if path.is_null() {
                return Err(FinditErr::InvalidArg);
            }
            // SAFETY: path points to path_len readable bytes.
            let path = unsafe { raw_bytes(path, path_len)? };
            engine.record_open(path).map_err(engine_error)
        })
    }
}

export! {
    fn findit_string_free(string: *mut c_char) {
        let _ = boundary("findit_string_free", || {
            if !string.is_null() {
                // SAFETY: Every returned heap string came from into_raw and
                // ownership is transferred back exactly once, without edits.
                drop(unsafe { CString::from_raw(string) });
            }
            Ok(())
        });
    }
}

export! {
    fn findit_file_info_free(info: *mut FinditFileInfo) {
        let _ = boundary("findit_file_info_free", || {
            // SAFETY: A non-NULL pointer refers to initialized writable info.
            if let Some(info) = unsafe { info.as_mut() } {
                let path = std::mem::replace(&mut info.path, ptr::null_mut());
                if !path.is_null() {
                    // SAFETY: path is a CString allocation returned by us.
                    drop(unsafe { CString::from_raw(path) });
                }
            }
            Ok(())
        });
    }
}

export! {
    fn findit_set_log_cb(cb: FinditLogCb, user: *mut c_void) {
        let _ = boundary("findit_set_log_cb", || {
            let user = user as usize;
            let sink: Option<log::Sink> = cb.map(|callback| {
                Box::new(move |level: log::Level, message: &str| {
                    // log.zig uses a 1024-byte stack C string, truncating bytes
                    // rather than Unicode scalars when the formatted line fills it.
                    let mut buffer = [0u8; 1024];
                    let len = message.len().min(buffer.len() - 1);
                    buffer[..len].copy_from_slice(&message.as_bytes()[..len]);
                    let level = match level {
                        log::Level::Error => FinditLogLevel::Error,
                        log::Level::Warn => FinditLogLevel::Warn,
                        log::Level::Info => FinditLogLevel::Info,
                        log::Level::Debug => FinditLogLevel::Debug,
                    };
                    // SAFETY: The host keeps cb/user live while registered;
                    // buffer remains valid until this callback returns.
                    unsafe { callback(user as *mut c_void, level, buffer.as_ptr().cast()) };
                }) as log::Sink
            });
            log::set_sink(sink);
            Ok(())
        });
    }
}

export! {
    fn findit_set_embed_cb(cb: FinditEmbedCb, user: *mut c_void, dim: usize) {
        let _ = boundary("findit_set_embed_cb", || {
            let user = user as usize;
            semantic::set_embedder(cb.map(|callback| semantic::Embedder {
                call: Arc::new(move |text, out| {
                    // SAFETY: The host promises a thread-safe embedder and
                    // keeps cb/user alive until outstanding calls complete.
                    unsafe {
                        callback(
                            user as *mut c_void,
                            text.as_ptr().cast(),
                            text.len(),
                            out.as_mut_ptr(),
                            out.len(),
                        ) == 0
                    }
                }),
                dim,
                model_id: 0,
            }));
            Ok(())
        });
    }
}

export! {
    fn findit_semantic_available() -> c_int {
        boundary("findit_semantic_available", || Ok(c_int::from(semantic::is_available())))
            .unwrap_or(0)
    }
}

export! {
    fn findit_semantic_stats(
        engine: *mut FinditEngine,
        out_vectors: *mut u32,
        out_bytes: *mut u64,
    ) -> FinditErr {
        error_boundary("findit_semantic_stats", || {
            // SAFETY: Temporarily retain the live caller-owned handle.
            let engine = unsafe { engine_arc(engine)? };
            if !out_vectors.is_null() {
                let shared = engine.shared.lock().unwrap();
                let count = shared.semantic.as_ref().map_or(0, |store| store.vector_count());
                // SAFETY: Each non-NULL output points to writable scalar storage.
                unsafe { out_vectors.write(count) };
            }
            if !out_bytes.is_null() {
                let mut bytes = 0u64;
                if let Some(directory) = engine.app_support_dir.as_deref() {
                    use std::os::unix::ffi::OsStrExt;
                    let directory = std::path::Path::new(std::ffi::OsStr::from_bytes(directory));
                    for name in ["semantic.sqlite", "semantic.sqlite-wal", "semantic.sqlite-shm"] {
                        let path = directory.join("index").join(name);
                        if let Ok(metadata) = std::fs::metadata(path) {
                            bytes += metadata.len();
                        }
                    }
                }
                // SAFETY: Non-NULL out_bytes points to writable u64 storage.
                unsafe { out_bytes.write(bytes) };
            }
            Ok(())
        })
    }
}

export! {
    fn findit_engine_set_scope(engine: *mut FinditEngine, abs_path: *const c_char) -> FinditErr {
        error_boundary("findit_engine_set_scope", || {
            // SAFETY: Inputs are live engine and optional NUL-terminated path.
            let engine = unsafe { engine_arc(engine)? };
            // SAFETY: NULL clears scope; a non-NULL path is borrowed this call.
            let path = unsafe { optional_cstr(abs_path)? };
            search::set_scope(&engine, path);
            Ok(())
        })
    }
}

export! {
    fn findit_engine_history(
        engine: *mut FinditEngine,
        file_id: u32,
        out_json: *mut *mut c_char,
    ) -> FinditErr {
        error_boundary("findit_engine_history", || {
            // SAFETY: Retain the live engine for the duration of the operation.
            let engine = unsafe { engine_arc(engine)? };
            if out_json.is_null() {
                return Err(FinditErr::InvalidArg);
            }
            // SAFETY: out_json points to writable, possibly uninitialized storage.
            unsafe { out_json.write(ptr::null_mut()) };
            let path = {
                let shared = engine.shared.lock().unwrap();
                shared.index.get(file_id).ok_or(FinditErr::NotFound)?;
                shared.index.path_alloc(file_id).map_err(|_| FinditErr::Nomem)?
            };
            let json = owned_cstr(engine.history.lineage_json(&path).into_bytes())?;
            // SAFETY: Transfer CString ownership through the validated output.
            unsafe { out_json.write(json) };
            Ok(())
        })
    }
}

export! {
    fn findit_engine_history_lookup(
        engine: *mut FinditEngine,
        old_path: *const c_char,
        old_path_len: usize,
        out: *mut FinditFileInfo,
    ) -> FinditErr {
        error_boundary("findit_engine_history_lookup", || {
            // SAFETY: The handle is retained until lookup finishes.
            let engine = unsafe { engine_arc(engine)? };
            if old_path.is_null() || old_path_len == 0 || out.is_null() {
                return Err(FinditErr::InvalidArg);
            }
            // SAFETY: old_path_len bytes are readable for this call.
            let path = unsafe { raw_bytes(old_path, old_path_len)? };
            let canonical = findit_core::history::canonicalize(path);
            let resolved = engine.history.resolve(&canonical);
            let final_path = resolved.as_ref().map_or(canonical.as_slice(), |value| &value.path);
            let id = engine.shared.lock().unwrap().index.lookup_path(final_path);
            let info = if let Some(id) = id {
                file_info_to_c(engine.file_info(id).ok_or(FinditErr::NotFound)?)?
            } else {
                // Zig returns last-known location with zero metadata, including
                // flags; it does not set HIT_DELETED or any file flag here.
                let resolved = resolved.ok_or(FinditErr::NotFound)?;
                FinditFileInfo {
                    file_id: 0,
                    kind: 0,
                    file_flags: 0,
                    size: 0,
                    mtime_ns: 0,
                    inode: 0,
                    path: owned_cstr(resolved.path)?,
                }
            };
            // SAFETY: out is initialized only on success and owns its CString.
            unsafe { out.write(info) };
            Ok(())
        })
    }
}

export! {
    fn findit_engine_compact(engine: *mut FinditEngine) -> FinditErr {
        error_boundary("findit_engine_compact", || {
            // SAFETY: Retain a live engine while compacting.
            let engine = unsafe { engine_arc(engine)? };
            if engine.stopping() {
                return Err(FinditErr::Busy);
            }
            engine.compact_now().map_err(|error| {
                log::log(log::Level::Error, format_args!("compact failed: {error}"));
                if error.kind() == std::io::ErrorKind::OutOfMemory {
                    FinditErr::Nomem
                } else {
                    FinditErr::Io
                }
            })
        })
    }
}

export! {
    fn findit_engine_reload_config(
        engine: *mut FinditEngine,
        config: *const FinditConfig,
    ) -> FinditErr {
        error_boundary("findit_engine_reload_config", || {
            // SAFETY: The engine and config are borrowed for this operation.
            let engine = unsafe { engine_arc(engine)? };
            if config.is_null() {
                return Err(FinditErr::InvalidArg);
            }
            if engine.stopping() {
                return Err(FinditErr::Busy);
            }
            // SAFETY: Config strings are copied; preserve the original callback.
            let options = unsafe { options_from_config(config, engine.status_cb.clone())? };
            engine.reload_config(options).map_err(engine_error)
        })
    }
}

export! {
    fn findit_engine_reindex(engine: *mut FinditEngine) -> FinditErr {
        error_boundary("findit_engine_reindex", || {
            // SAFETY: Retain the caller's live engine.
            let engine = unsafe { engine_arc(engine)? };
            if engine.stopping() {
                return Err(FinditErr::Busy);
            }
            engine.reindex();
            Ok(())
        })
    }
}

export! {
    fn findit_engine_content_snippets(
        engine: *mut FinditEngine,
        file_id: u32,
        query: *const c_char,
        query_len: usize,
        out_json: *mut *mut c_char,
    ) -> FinditErr {
        error_boundary("findit_engine_content_snippets", || {
            // SAFETY: Retain the live caller-owned engine.
            let engine = unsafe { engine_arc(engine)? };
            if out_json.is_null() {
                return Err(FinditErr::InvalidArg);
            }
            // SAFETY: Output points to writable storage, cleared before failure.
            unsafe { out_json.write(ptr::null_mut()) };
            // SAFETY: Query bytes are readable; NULL with zero length is empty.
            let query = unsafe { raw_bytes(query, query_len)? };
            let json = engine.content_snippets_json(file_id, query).map_err(status_error)?;
            let json = owned_cstr(json.into_bytes())?;
            // SAFETY: Transfer ownership of the CString to the caller.
            unsafe { out_json.write(json) };
            Ok(())
        })
    }
}

export! {
    fn findit_engine_repo_info(
        engine: *mut FinditEngine,
        repo_id: u32,
        out_json: *mut *mut c_char,
    ) -> FinditErr {
        error_boundary("findit_engine_repo_info", || {
            // SAFETY: Temporarily retain a live engine.
            let engine = unsafe { engine_arc(engine)? };
            if out_json.is_null() {
                return Err(FinditErr::InvalidArg);
            }
            // SAFETY: out_json is writable, possibly uninitialized storage.
            unsafe { out_json.write(ptr::null_mut()) };
            let json = engine.repo_info_json(repo_id).ok_or(FinditErr::NotFound)?;
            let json = owned_cstr(json.into_bytes())?;
            // SAFETY: The caller owns the returned CString.
            unsafe { out_json.write(json) };
            Ok(())
        })
    }
}

export! {
    fn findit_engine_set_context(engine: *mut FinditEngine, abs_path: *const c_char) -> FinditErr {
        error_boundary("findit_engine_set_context", || {
            // SAFETY: Engine is live; abs_path is either NULL or a C string.
            let engine = unsafe { engine_arc(engine)? };
            // SAFETY: The optional C string is borrowed for the duration.
            let path = unsafe { optional_cstr(abs_path)? };
            engine.set_context(path);
            Ok(())
        })
    }
}

export! {
    fn findit_engine_volumes(engine: *mut FinditEngine, out_json: *mut *mut c_char) -> FinditErr {
        error_boundary("findit_engine_volumes", || {
            // SAFETY: Retain the live engine handle.
            let engine = unsafe { engine_arc(engine)? };
            if out_json.is_null() {
                return Err(FinditErr::InvalidArg);
            }
            // SAFETY: The validated out pointer is writable on both paths.
            unsafe { out_json.write(ptr::null_mut()) };
            let json = owned_cstr(volumes::to_json(&engine).into_bytes())?;
            // SAFETY: Transfer the returned CString allocation.
            unsafe { out_json.write(json) };
            Ok(())
        })
    }
}

export! {
    fn findit_engine_forget_volume(engine: *mut FinditEngine, volume_id: u32) -> FinditErr {
        error_boundary("findit_engine_forget_volume", || {
            // SAFETY: Retain the caller's live handle while forgetting records.
            let engine = unsafe { engine_arc(engine)? };
            if engine.stopping() {
                return Err(FinditErr::Busy);
            }
            volumes::forget(&engine, volume_id).map_err(|_| FinditErr::NotFound)
        })
    }
}

export! {
    fn findit_engine_live_service(engine: *mut FinditEngine, socket_path: *const c_char) -> FinditErr {
        error_boundary("findit_engine_live_service", || {
            // SAFETY: Retain the caller's live handle while (re)starting the server.
            let engine = unsafe { engine_arc(engine)? };
            // SAFETY: The optional C string is borrowed for the duration.
            let path = unsafe { optional_cstr(socket_path)? };
            let Some(path) = path else {
                findit_engine::live_service::stop(&engine);
                return Ok(());
            };
            if engine.stopping() {
                return Err(FinditErr::Busy);
            }
            // rfrust item 5: a plain path (previews off) or an options JSON
            // object `{"socket":…,"preview_text":bool}`; same symbol and ABI.
            let (path, options) =
                findit_engine::live_service::ServiceOptions::parse_start_argument(path)
                    .map_err(|_| FinditErr::InvalidArg)?;
            findit_engine::live_service::start_with_options(&engine, &path, options).map_err(|error| match error.kind() {
                std::io::ErrorKind::InvalidInput => FinditErr::InvalidArg,
                std::io::ErrorKind::AddrInUse => FinditErr::Busy,
                _ => FinditErr::Io,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{offset_of, size_of};

    // SAFETY: Linked from c/layout_check.c compiled against include/findit.h in build.rs.
    unsafe extern "C" {
        fn findit_layout_sizeof_span() -> usize;
        fn findit_layout_offsetof_span_atom() -> usize;
        fn findit_layout_offsetof_span_field() -> usize;
        fn findit_layout_offsetof_span_start() -> usize;
        fn findit_layout_offsetof_span_len() -> usize;

        fn findit_layout_sizeof_config() -> usize;
        fn findit_layout_offsetof_config_app_support_dir() -> usize;
        fn findit_layout_offsetof_config_roots() -> usize;
        fn findit_layout_offsetof_config_root_count() -> usize;
        fn findit_layout_offsetof_config_exclude_names() -> usize;
        fn findit_layout_offsetof_config_exclude_name_count() -> usize;
        fn findit_layout_offsetof_config_exclude_paths() -> usize;
        fn findit_layout_offsetof_config_exclude_path_count() -> usize;
        fn findit_layout_offsetof_config_index_applications() -> usize;
        fn findit_layout_offsetof_config_index_hidden_files() -> usize;
        fn findit_layout_offsetof_config_max_results() -> usize;
        fn findit_layout_offsetof_config_shortlist_max() -> usize;
        fn findit_layout_offsetof_config_use_frizbee() -> usize;
        fn findit_layout_offsetof_config_index_entire_disk() -> usize;
        fn findit_layout_offsetof_config_ignore_file() -> usize;
        fn findit_layout_offsetof_config_persist() -> usize;
        fn findit_layout_offsetof_config_bookmark_names() -> usize;
        fn findit_layout_offsetof_config_bookmark_paths() -> usize;
        fn findit_layout_offsetof_config_bookmark_count() -> usize;
        fn findit_layout_offsetof_config_index_content() -> usize;
        fn findit_layout_offsetof_config_content_max_bytes() -> usize;
        fn findit_layout_offsetof_config_keep_offline_volumes() -> usize;
        fn findit_layout_offsetof_config_include_exts() -> usize;
        fn findit_layout_offsetof_config_include_ext_count() -> usize;
        fn findit_layout_offsetof_config_exclude_exts() -> usize;
        fn findit_layout_offsetof_config_exclude_ext_count() -> usize;
        fn findit_layout_offsetof_config_index_tags() -> usize;
        fn findit_layout_offsetof_config_index_semantic() -> usize;
        fn findit_layout_offsetof_config_external_content() -> usize;

        fn findit_layout_sizeof_status() -> usize;
        fn findit_layout_offsetof_status_state() -> usize;
        fn findit_layout_offsetof_status_last_error() -> usize;
        fn findit_layout_offsetof_status_snapshot_gen() -> usize;
        fn findit_layout_offsetof_status_file_count() -> usize;
        fn findit_layout_offsetof_status_pending_live_ops() -> usize;
        fn findit_layout_offsetof_status_pinned_generations() -> usize;
        fn findit_layout_offsetof_status_snapshot_bytes() -> usize;
        fn findit_layout_offsetof_status_walk_files_seen() -> usize;
        fn findit_layout_offsetof_status_walk_files_indexed() -> usize;
        fn findit_layout_offsetof_status_message() -> usize;
        fn findit_layout_offsetof_status_delta_ops() -> usize;
        fn findit_layout_offsetof_status_history_count() -> usize;
        fn findit_layout_offsetof_status_last_fsevent_ms() -> usize;
        fn findit_layout_offsetof_status_compact_count() -> usize;
        fn findit_layout_offsetof_status_launch_mmap_ns() -> usize;
        fn findit_layout_offsetof_status_content_files() -> usize;
        fn findit_layout_offsetof_status_content_pending() -> usize;
        fn findit_layout_offsetof_status_volumes_offline() -> usize;
        fn findit_layout_offsetof_status_repo_count() -> usize;

        fn findit_layout_sizeof_hit() -> usize;
        fn findit_layout_offsetof_hit_file_id() -> usize;
        fn findit_layout_offsetof_hit_score() -> usize;
        fn findit_layout_offsetof_hit_flags() -> usize;
        fn findit_layout_offsetof_hit_path_off() -> usize;
        fn findit_layout_offsetof_hit_path_len() -> usize;
        fn findit_layout_offsetof_hit_basename_off() -> usize;
        fn findit_layout_offsetof_hit_basename_len() -> usize;
        fn findit_layout_offsetof_hit_size() -> usize;
        fn findit_layout_offsetof_hit_mtime_ns() -> usize;
        fn findit_layout_offsetof_hit_kind() -> usize;
        fn findit_layout_offsetof_hit_file_flags() -> usize;
        fn findit_layout_offsetof_hit_match_mask() -> usize;
        fn findit_layout_offsetof_hit_spans_off() -> usize;
        fn findit_layout_offsetof_hit_spans_len() -> usize;
        fn findit_layout_offsetof_hit_repo_id() -> usize;

        fn findit_layout_sizeof_hits() -> usize;
        fn findit_layout_offsetof_hits_items() -> usize;
        fn findit_layout_offsetof_hits_count() -> usize;
        fn findit_layout_offsetof_hits_path_blob() -> usize;
        fn findit_layout_offsetof_hits_path_blob_len() -> usize;
        fn findit_layout_offsetof_hits_query_id() -> usize;
        fn findit_layout_offsetof_hits_snapshot_gen() -> usize;
        fn findit_layout_offsetof_hits_elapsed_ns() -> usize;
        fn findit_layout_offsetof_hits_spans() -> usize;
        fn findit_layout_offsetof_hits_spans_count() -> usize;
        fn findit_layout_offsetof_hits_candidates() -> usize;
        fn findit_layout_offsetof_hits_scored() -> usize;
        fn findit_layout_offsetof_hits_atom_count() -> usize;
        fn findit_layout_offsetof_hits_filter_error() -> usize;

        fn findit_layout_sizeof_file_info() -> usize;
        fn findit_layout_offsetof_file_info_file_id() -> usize;
        fn findit_layout_offsetof_file_info_kind() -> usize;
        fn findit_layout_offsetof_file_info_file_flags() -> usize;
        fn findit_layout_offsetof_file_info_size() -> usize;
        fn findit_layout_offsetof_file_info_mtime_ns() -> usize;
        fn findit_layout_offsetof_file_info_inode() -> usize;
        fn findit_layout_offsetof_file_info_path() -> usize;
    }

    #[test]
    fn c_abi_struct_layouts_match_header() {
        // SAFETY: All functions are pure size/offset getters from layout_check.c.
        unsafe {
            assert_eq!(size_of::<FinditSpan>(), findit_layout_sizeof_span());
            assert_eq!(
                offset_of!(FinditSpan, atom),
                findit_layout_offsetof_span_atom()
            );
            assert_eq!(
                offset_of!(FinditSpan, field),
                findit_layout_offsetof_span_field()
            );
            assert_eq!(
                offset_of!(FinditSpan, start),
                findit_layout_offsetof_span_start()
            );
            assert_eq!(
                offset_of!(FinditSpan, len),
                findit_layout_offsetof_span_len()
            );

            assert_eq!(size_of::<FinditConfig>(), findit_layout_sizeof_config());
            assert_eq!(
                offset_of!(FinditConfig, app_support_dir),
                findit_layout_offsetof_config_app_support_dir()
            );
            assert_eq!(
                offset_of!(FinditConfig, roots),
                findit_layout_offsetof_config_roots()
            );
            assert_eq!(
                offset_of!(FinditConfig, root_count),
                findit_layout_offsetof_config_root_count()
            );
            assert_eq!(
                offset_of!(FinditConfig, exclude_names),
                findit_layout_offsetof_config_exclude_names()
            );
            assert_eq!(
                offset_of!(FinditConfig, exclude_name_count),
                findit_layout_offsetof_config_exclude_name_count()
            );
            assert_eq!(
                offset_of!(FinditConfig, exclude_paths),
                findit_layout_offsetof_config_exclude_paths()
            );
            assert_eq!(
                offset_of!(FinditConfig, exclude_path_count),
                findit_layout_offsetof_config_exclude_path_count()
            );
            assert_eq!(
                offset_of!(FinditConfig, index_applications),
                findit_layout_offsetof_config_index_applications()
            );
            assert_eq!(
                offset_of!(FinditConfig, index_hidden_files),
                findit_layout_offsetof_config_index_hidden_files()
            );
            assert_eq!(
                offset_of!(FinditConfig, max_results),
                findit_layout_offsetof_config_max_results()
            );
            assert_eq!(
                offset_of!(FinditConfig, shortlist_max),
                findit_layout_offsetof_config_shortlist_max()
            );
            assert_eq!(
                offset_of!(FinditConfig, use_frizbee),
                findit_layout_offsetof_config_use_frizbee()
            );
            assert_eq!(
                offset_of!(FinditConfig, index_entire_disk),
                findit_layout_offsetof_config_index_entire_disk()
            );
            assert_eq!(
                offset_of!(FinditConfig, ignore_file),
                findit_layout_offsetof_config_ignore_file()
            );
            assert_eq!(
                offset_of!(FinditConfig, persist),
                findit_layout_offsetof_config_persist()
            );
            assert_eq!(
                offset_of!(FinditConfig, bookmark_names),
                findit_layout_offsetof_config_bookmark_names()
            );
            assert_eq!(
                offset_of!(FinditConfig, bookmark_paths),
                findit_layout_offsetof_config_bookmark_paths()
            );
            assert_eq!(
                offset_of!(FinditConfig, bookmark_count),
                findit_layout_offsetof_config_bookmark_count()
            );
            assert_eq!(
                offset_of!(FinditConfig, index_content),
                findit_layout_offsetof_config_index_content()
            );
            assert_eq!(
                offset_of!(FinditConfig, content_max_bytes),
                findit_layout_offsetof_config_content_max_bytes()
            );
            assert_eq!(
                offset_of!(FinditConfig, keep_offline_volumes),
                findit_layout_offsetof_config_keep_offline_volumes()
            );
            assert_eq!(
                offset_of!(FinditConfig, include_exts),
                findit_layout_offsetof_config_include_exts()
            );
            assert_eq!(
                offset_of!(FinditConfig, include_ext_count),
                findit_layout_offsetof_config_include_ext_count()
            );
            assert_eq!(
                offset_of!(FinditConfig, exclude_exts),
                findit_layout_offsetof_config_exclude_exts()
            );
            assert_eq!(
                offset_of!(FinditConfig, exclude_ext_count),
                findit_layout_offsetof_config_exclude_ext_count()
            );
            assert_eq!(
                offset_of!(FinditConfig, index_tags),
                findit_layout_offsetof_config_index_tags()
            );
            assert_eq!(
                offset_of!(FinditConfig, index_semantic),
                findit_layout_offsetof_config_index_semantic()
            );
            assert_eq!(
                offset_of!(FinditConfig, external_content),
                findit_layout_offsetof_config_external_content()
            );

            assert_eq!(size_of::<FinditStatus>(), findit_layout_sizeof_status());
            assert_eq!(
                offset_of!(FinditStatus, state),
                findit_layout_offsetof_status_state()
            );
            assert_eq!(
                offset_of!(FinditStatus, last_error),
                findit_layout_offsetof_status_last_error()
            );
            assert_eq!(
                offset_of!(FinditStatus, snapshot_gen),
                findit_layout_offsetof_status_snapshot_gen()
            );
            assert_eq!(
                offset_of!(FinditStatus, file_count),
                findit_layout_offsetof_status_file_count()
            );
            assert_eq!(
                offset_of!(FinditStatus, pending_live_ops),
                findit_layout_offsetof_status_pending_live_ops()
            );
            assert_eq!(
                offset_of!(FinditStatus, pinned_generations),
                findit_layout_offsetof_status_pinned_generations()
            );
            assert_eq!(
                offset_of!(FinditStatus, snapshot_bytes),
                findit_layout_offsetof_status_snapshot_bytes()
            );
            assert_eq!(
                offset_of!(FinditStatus, walk_files_seen),
                findit_layout_offsetof_status_walk_files_seen()
            );
            assert_eq!(
                offset_of!(FinditStatus, walk_files_indexed),
                findit_layout_offsetof_status_walk_files_indexed()
            );
            assert_eq!(
                offset_of!(FinditStatus, message),
                findit_layout_offsetof_status_message()
            );
            assert_eq!(
                offset_of!(FinditStatus, delta_ops),
                findit_layout_offsetof_status_delta_ops()
            );
            assert_eq!(
                offset_of!(FinditStatus, history_count),
                findit_layout_offsetof_status_history_count()
            );
            assert_eq!(
                offset_of!(FinditStatus, last_fsevent_ms),
                findit_layout_offsetof_status_last_fsevent_ms()
            );
            assert_eq!(
                offset_of!(FinditStatus, compact_count),
                findit_layout_offsetof_status_compact_count()
            );
            assert_eq!(
                offset_of!(FinditStatus, launch_mmap_ns),
                findit_layout_offsetof_status_launch_mmap_ns()
            );
            assert_eq!(
                offset_of!(FinditStatus, content_files),
                findit_layout_offsetof_status_content_files()
            );
            assert_eq!(
                offset_of!(FinditStatus, content_pending),
                findit_layout_offsetof_status_content_pending()
            );
            assert_eq!(
                offset_of!(FinditStatus, volumes_offline),
                findit_layout_offsetof_status_volumes_offline()
            );
            assert_eq!(
                offset_of!(FinditStatus, repo_count),
                findit_layout_offsetof_status_repo_count()
            );

            assert_eq!(size_of::<FinditHit>(), findit_layout_sizeof_hit());
            assert_eq!(
                offset_of!(FinditHit, file_id),
                findit_layout_offsetof_hit_file_id()
            );
            assert_eq!(
                offset_of!(FinditHit, score),
                findit_layout_offsetof_hit_score()
            );
            assert_eq!(
                offset_of!(FinditHit, flags),
                findit_layout_offsetof_hit_flags()
            );
            assert_eq!(
                offset_of!(FinditHit, path_off),
                findit_layout_offsetof_hit_path_off()
            );
            assert_eq!(
                offset_of!(FinditHit, path_len),
                findit_layout_offsetof_hit_path_len()
            );
            assert_eq!(
                offset_of!(FinditHit, basename_off),
                findit_layout_offsetof_hit_basename_off()
            );
            assert_eq!(
                offset_of!(FinditHit, basename_len),
                findit_layout_offsetof_hit_basename_len()
            );
            assert_eq!(
                offset_of!(FinditHit, size),
                findit_layout_offsetof_hit_size()
            );
            assert_eq!(
                offset_of!(FinditHit, mtime_ns),
                findit_layout_offsetof_hit_mtime_ns()
            );
            assert_eq!(
                offset_of!(FinditHit, kind),
                findit_layout_offsetof_hit_kind()
            );
            assert_eq!(
                offset_of!(FinditHit, file_flags),
                findit_layout_offsetof_hit_file_flags()
            );
            assert_eq!(
                offset_of!(FinditHit, match_mask),
                findit_layout_offsetof_hit_match_mask()
            );
            assert_eq!(
                offset_of!(FinditHit, spans_off),
                findit_layout_offsetof_hit_spans_off()
            );
            assert_eq!(
                offset_of!(FinditHit, spans_len),
                findit_layout_offsetof_hit_spans_len()
            );
            assert_eq!(
                offset_of!(FinditHit, repo_id),
                findit_layout_offsetof_hit_repo_id()
            );

            assert_eq!(size_of::<FinditHits>(), findit_layout_sizeof_hits());
            assert_eq!(
                offset_of!(FinditHits, items),
                findit_layout_offsetof_hits_items()
            );
            assert_eq!(
                offset_of!(FinditHits, count),
                findit_layout_offsetof_hits_count()
            );
            assert_eq!(
                offset_of!(FinditHits, path_blob),
                findit_layout_offsetof_hits_path_blob()
            );
            assert_eq!(
                offset_of!(FinditHits, path_blob_len),
                findit_layout_offsetof_hits_path_blob_len()
            );
            assert_eq!(
                offset_of!(FinditHits, query_id),
                findit_layout_offsetof_hits_query_id()
            );
            assert_eq!(
                offset_of!(FinditHits, snapshot_gen),
                findit_layout_offsetof_hits_snapshot_gen()
            );
            assert_eq!(
                offset_of!(FinditHits, elapsed_ns),
                findit_layout_offsetof_hits_elapsed_ns()
            );
            assert_eq!(
                offset_of!(FinditHits, spans),
                findit_layout_offsetof_hits_spans()
            );
            assert_eq!(
                offset_of!(FinditHits, spans_count),
                findit_layout_offsetof_hits_spans_count()
            );
            assert_eq!(
                offset_of!(FinditHits, candidates),
                findit_layout_offsetof_hits_candidates()
            );
            assert_eq!(
                offset_of!(FinditHits, scored),
                findit_layout_offsetof_hits_scored()
            );
            assert_eq!(
                offset_of!(FinditHits, atom_count),
                findit_layout_offsetof_hits_atom_count()
            );
            assert_eq!(
                offset_of!(FinditHits, filter_error),
                findit_layout_offsetof_hits_filter_error()
            );

            assert_eq!(
                size_of::<FinditFileInfo>(),
                findit_layout_sizeof_file_info()
            );
            assert_eq!(
                offset_of!(FinditFileInfo, file_id),
                findit_layout_offsetof_file_info_file_id()
            );
            assert_eq!(
                offset_of!(FinditFileInfo, kind),
                findit_layout_offsetof_file_info_kind()
            );
            assert_eq!(
                offset_of!(FinditFileInfo, file_flags),
                findit_layout_offsetof_file_info_file_flags()
            );
            assert_eq!(
                offset_of!(FinditFileInfo, size),
                findit_layout_offsetof_file_info_size()
            );
            assert_eq!(
                offset_of!(FinditFileInfo, mtime_ns),
                findit_layout_offsetof_file_info_mtime_ns()
            );
            assert_eq!(
                offset_of!(FinditFileInfo, inode),
                findit_layout_offsetof_file_info_inode()
            );
            assert_eq!(
                offset_of!(FinditFileInfo, path),
                findit_layout_offsetof_file_info_path()
            );
        }
    }
}

#[cfg(test)]
mod abi_tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::mem::MaybeUninit;
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Mutex, MutexGuard, PoisonError};
    use std::time::{Duration, Instant};

    static GLOBAL_CALLBACKS: Mutex<()> = Mutex::new(());

    // Capture callbacks are process-global: producers must share the same lock
    // as the tests that install them, until engine_free joins their workers.
    fn serial() -> MutexGuard<'static, ()> {
        GLOBAL_CALLBACKS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    struct ClearCallbacks;

    impl Drop for ClearCallbacks {
        fn drop(&mut self) {
            // SAFETY: NULL callbacks unregister and do not access user pointers.
            unsafe {
                findit_set_log_cb(None, ptr::null_mut());
                findit_set_embed_cb(None, ptr::null_mut(), 0);
            }
        }
    }

    struct Fixture {
        engine: *mut FinditEngine,
        root: tempfile::TempDir,
    }

    impl Fixture {
        fn new(paths: &[&str]) -> Self {
            let root = tempfile::tempdir().unwrap();
            for relative in paths {
                let path = root.path().join(relative);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, b"fixture text\n").unwrap();
            }
            Self::start(root, None, ptr::null_mut())
        }

        fn start(root: tempfile::TempDir, callback: FinditStatusCb, user: *mut c_void) -> Self {
            let root_c =
                CString::new(root.path().canonicalize().unwrap().as_os_str().as_bytes()).unwrap();
            let roots = [root_c.as_ptr()];
            let config = FinditConfig {
                roots: roots.as_ptr(),
                root_count: roots.len(),
                ..FinditConfig::default()
            };
            let mut error = FinditErr::Io;
            // SAFETY: Config, roots and callback context live through creation;
            // the engine copies config strings before returning.
            let engine = unsafe { findit_engine_new(&config, callback, user, &mut error) };
            assert_eq!(error, FinditErr::Ok);
            assert!(!engine.is_null());
            Self { engine, root }
        }

        fn ready(&self) -> FinditStatus {
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                let mut status = FinditStatus::default();
                // SAFETY: Fixture owns the live handle and writable status.
                let error = unsafe { findit_engine_status(self.engine, &mut status) };
                assert_eq!(error, FinditErr::Ok);
                if matches!(
                    status.state,
                    FinditIndexState::Ready | FinditIndexState::Error
                ) {
                    assert_eq!(status.state, FinditIndexState::Ready);
                    return status;
                }
                assert!(Instant::now() < deadline, "walk did not become ready");
                std::thread::sleep(Duration::from_millis(1));
            }
        }

        fn path(&self, relative: &str) -> Vec<u8> {
            self.root
                .path()
                .canonicalize()
                .unwrap()
                .join(relative)
                .as_os_str()
                .as_bytes()
                .to_vec()
        }

        fn search(&self, query_id: u64, query: &[u8]) -> Collected {
            let mut collected = Collected::default();
            let query_pointer = if query.is_empty() {
                ptr::null()
            } else {
                query.as_ptr().cast()
            };
            // SAFETY: Inputs and collector remain live through the synchronous
            // callback; collect copies all callback-only buffers.
            let error = unsafe {
                findit_engine_search(
                    self.engine,
                    query_id,
                    query_pointer,
                    query.len(),
                    Some(collect),
                    (&mut collected as *mut Collected).cast(),
                )
            };
            assert_eq!(error, FinditErr::Ok);
            assert_eq!(collected.error, Some(FinditErr::Ok));
            assert_eq!(collected.calls, 1);
            assert_eq!(collected.query_id, query_id);
            collected
        }

        fn record_open(&self, path: &[u8]) {
            assert_eq!(
                // SAFETY: Fixture retains the engine and path is readable.
                unsafe { findit_engine_record_open(self.engine, path.as_ptr().cast(), path.len()) },
                FinditErr::Ok
            );
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            // SAFETY: Fixture is the sole owner of the leaked engine handle.
            unsafe { findit_engine_free(self.engine) };
        }
    }

    #[derive(Default)]
    struct Collected {
        calls: usize,
        error: Option<FinditErr>,
        query_id: u64,
        items: Vec<FinditHit>,
        blob: Vec<u8>,
        spans: Vec<FinditSpan>,
        atom_count: u32,
        filter_error: u32,
    }

    impl Collected {
        fn path(&self, index: usize) -> &[u8] {
            let hit = &self.items[index];
            &self.blob[hit.path_off as usize..(hit.path_off + hit.path_len) as usize]
        }
    }

    unsafe extern "C" fn collect(user: *mut c_void, error: FinditErr, hits: *const FinditHits) {
        let _ = boundary("test search callback", || {
            // SAFETY: Fixture::search supplied a live exclusive Collected;
            // all nonempty buffers are borrowed only during this callback.
            unsafe {
                let collected = &mut *user.cast::<Collected>();
                collected.calls += 1;
                collected.error = Some(error);
                if let Some(hits) = hits.as_ref() {
                    collected.query_id = hits.query_id;
                    collected.atom_count = hits.atom_count;
                    collected.filter_error = hits.filter_error;
                    if hits.count != 0 {
                        collected.items =
                            std::slice::from_raw_parts(hits.items, hits.count).to_vec();
                    }
                    if hits.path_blob_len != 0 {
                        collected.blob = std::slice::from_raw_parts(
                            hits.path_blob.cast::<u8>(),
                            hits.path_blob_len,
                        )
                        .to_vec();
                    }
                    if hits.spans_count != 0 {
                        collected.spans =
                            std::slice::from_raw_parts(hits.spans, hits.spans_count).to_vec();
                    }
                }
            }
            Ok(())
        });
    }

    #[test]
    fn canceled_search_calls_back_once_with_null_hits_and_returns_canceled() {
        let fixture = Fixture::new(&["quartz.txt"]);
        fixture.ready();
        #[derive(Default)]
        struct Reply {
            calls: usize,
            error: Option<FinditErr>,
            null_hits: bool,
        }
        unsafe extern "C" fn canceled_reply(
            user: *mut c_void,
            error: FinditErr,
            hits: *const FinditHits,
        ) {
            // SAFETY: This test passes an exclusive Reply alive for the complete
            // synchronous callback; no pointer or borrowed hits escape it.
            let reply = unsafe { &mut *user.cast::<Reply>() };
            reply.calls += 1;
            reply.error = Some(error);
            reply.null_hits = hits.is_null();
        }
        let mut reply = Reply::default();
        // SAFETY: Fixture retains the engine, the literal query is readable,
        // and reply remains writable through the synchronous callback.
        let error = unsafe {
            findit_engine_cancel(fixture.engine, 7);
            findit_engine_search(
                fixture.engine,
                7,
                c"quartz".as_ptr(),
                6,
                Some(canceled_reply),
                (&mut reply as *mut Reply).cast(),
            )
        };
        assert_eq!(error, FinditErr::Canceled);
        assert_eq!(reply.calls, 1);
        assert_eq!(reply.error, Some(FinditErr::Canceled));
        assert!(reply.null_hits);
        assert_eq!(fixture.search(8, b"quartz").items.len(), 1);
    }

    #[test]
    fn cancel_during_completed_callback_does_not_change_delivered_result() {
        let fixture = Fixture::new(&["quartz.txt"]);
        fixture.ready();
        struct Reply {
            engine: *mut FinditEngine,
            calls: usize,
            error: Option<FinditErr>,
            nonnull: bool,
        }
        unsafe extern "C" fn cancel_on_reply(
            user: *mut c_void,
            error: FinditErr,
            hits: *const FinditHits,
        ) {
            // SAFETY: The test retains an exclusive Reply and the engine for
            // the full synchronous callback. No borrowed hits are retained.
            let reply = unsafe { &mut *user.cast::<Reply>() };
            reply.calls += 1;
            reply.error = Some(error);
            reply.nonnull = !hits.is_null();
            // SAFETY: Reply's handle is owned by the live fixture. Cancel is
            // deliberately issued after delivery begins to exercise this race.
            unsafe { findit_engine_cancel(reply.engine, 7) };
        }
        let mut reply = Reply {
            engine: fixture.engine,
            calls: 0,
            error: None,
            nonnull: false,
        };
        // SAFETY: All input pointers remain valid through the callback, which
        // mutates only the exclusive reply and the engine's atomic cutoff.
        let result = unsafe {
            findit_engine_search(
                fixture.engine,
                7,
                c"quartz".as_ptr(),
                6,
                Some(cancel_on_reply),
                (&mut reply as *mut Reply).cast(),
            )
        };
        assert_eq!(result, FinditErr::Ok);
        assert_eq!(reply.calls, 1);
        assert_eq!(reply.error, Some(FinditErr::Ok));
        assert!(reply.nonnull);
        assert_eq!(fixture.search(8, b"quartz").items.len(), 1);
    }

    // engine/tests/abi_test.zig:73
    #[test]
    fn c_abi_findit_engine_free_while_walking_large_tree_5k_files() {
        let _serial = serial();
        let root = tempfile::tempdir().unwrap();
        for directory in 0..50 {
            let path = root.path().join(format!("d_{directory}"));
            std::fs::create_dir(&path).unwrap();
            for file in 0..100 {
                std::fs::write(path.join(format!("file_{file}.txt")), []).unwrap();
            }
        }
        drop(Fixture::start(root, None, ptr::null_mut()));
    }

    // engine/tests/abi_test.zig:113
    #[test]
    fn c_abi_file_info_round_trips_path_and_handles_not_found() {
        let _serial = serial();
        let fixture = Fixture::new(&["sub/target_one.txt", "other.txt"]);
        fixture.ready();
        let hits = fixture.search(100, b"target one");
        assert_eq!(hits.items.len(), 1);
        let mut info = MaybeUninit::<FinditFileInfo>::uninit();
        // SAFETY: The handle is live and MaybeUninit supplies writable storage.
        unsafe {
            assert_eq!(
                findit_engine_file_info(fixture.engine, hits.items[0].file_id, info.as_mut_ptr()),
                FinditErr::Ok
            );
            let mut info = info.assume_init();
            assert_eq!(info.file_id, hits.items[0].file_id);
            assert_eq!(info.kind, FinditFileKind::File as u32);
            assert_eq!(
                CStr::from_ptr(info.path).to_bytes(),
                fixture.path("sub/target_one.txt")
            );
            findit_file_info_free(&mut info);
            assert!(info.path.is_null());
            findit_file_info_free(&mut info);
            assert_eq!(
                findit_engine_file_info(fixture.engine, 999_999, &mut info),
                FinditErr::NotFound
            );
        }
    }

    // engine/tests/abi_test.zig:184
    #[test]
    fn c_abi_record_open_moves_path_to_front_of_recents() {
        let _serial = serial();
        let fixture = Fixture::new(&["doc_alpha.txt", "doc_beta.txt", "doc_gamma.txt"]);
        fixture.ready();
        let hits = fixture.search(200, b"");
        assert_eq!(hits.items.len(), 3);
        assert!(
            hits.items
                .iter()
                .all(|hit| hit.flags & FINDIT_HIT_RECENT != 0)
        );
        let beta = fixture.path("doc_beta.txt");
        let gamma = fixture.path("doc_gamma.txt");
        fixture.record_open(&beta);
        let hits = fixture.search(201, b"");
        assert_eq!(hits.path(0), beta);
        assert_ne!(hits.items[0].flags & FINDIT_HIT_RECENT, 0);
        fixture.record_open(&gamma);
        let hits = fixture.search(202, b"");
        assert_eq!(hits.path(0), gamma);
        assert_eq!(hits.path(1), beta);
    }

    // engine/tests/abi_test.zig:280, extended to every pointer-taking export.
    #[test]
    fn c_abi_invalid_arguments_and_edge_cases() {
        let _serial = serial();
        // SAFETY: NULL is explicitly accepted/rejected without dereferencing;
        // non-NULL test outputs below are initialized writable values.
        unsafe {
            let mut error = FinditErr::Ok;
            assert!(findit_engine_new(ptr::null(), None, ptr::null_mut(), &mut error).is_null());
            assert_eq!(error, FinditErr::InvalidArg);
            assert!(
                findit_engine_new(&FinditConfig::default(), None, ptr::null_mut(), &mut error)
                    .is_null()
            );
            assert_eq!(error, FinditErr::InvalidArg);
            let invalid = FinditErr::InvalidArg;
            assert_eq!(
                findit_engine_status(ptr::null_mut(), ptr::null_mut()),
                invalid
            );
            assert_eq!(
                findit_engine_search(ptr::null_mut(), 1, ptr::null(), 0, None, ptr::null_mut()),
                invalid
            );
            assert_eq!(
                findit_engine_file_info(ptr::null_mut(), 1, ptr::null_mut()),
                invalid
            );
            assert_eq!(
                findit_engine_record_open(ptr::null_mut(), ptr::null(), 0),
                invalid
            );
            assert_eq!(
                findit_engine_set_scope(ptr::null_mut(), ptr::null()),
                invalid
            );
            assert_eq!(
                findit_engine_set_context(ptr::null_mut(), ptr::null()),
                invalid
            );
            assert_eq!(
                findit_engine_history(ptr::null_mut(), 1, ptr::null_mut()),
                invalid
            );
            assert_eq!(
                findit_engine_history_lookup(ptr::null_mut(), ptr::null(), 0, ptr::null_mut()),
                invalid
            );
            assert_eq!(findit_engine_compact(ptr::null_mut()), invalid);
            assert_eq!(
                findit_engine_reload_config(ptr::null_mut(), ptr::null()),
                invalid
            );
            assert_eq!(findit_engine_reindex(ptr::null_mut()), invalid);
            assert_eq!(
                findit_engine_content_snippets(ptr::null_mut(), 1, ptr::null(), 0, ptr::null_mut()),
                invalid
            );
            assert_eq!(
                findit_engine_repo_info(ptr::null_mut(), 1, ptr::null_mut()),
                invalid
            );
            assert_eq!(
                findit_engine_volumes(ptr::null_mut(), ptr::null_mut()),
                invalid
            );
            assert_eq!(findit_engine_forget_volume(ptr::null_mut(), 1), invalid);
            assert_eq!(
                findit_semantic_stats(ptr::null_mut(), ptr::null_mut(), ptr::null_mut()),
                invalid
            );
            findit_engine_cancel(ptr::null_mut(), 0);
            findit_engine_free(ptr::null_mut());
            findit_string_free(ptr::null_mut());
            findit_file_info_free(ptr::null_mut());
        }
    }

    // engine/src/engine_test.zig:296
    #[test]
    fn c_abi_new_status_search_file_info_record_open_free() {
        let _serial = serial();
        let fixture = Fixture::new(&["abi_one.txt", "sub/abi_two.txt"]);
        assert_eq!(fixture.ready().file_count, 4);
        let hits = fixture.search(7, b"abi two");
        assert_eq!(hits.items.len(), 1);
        assert!(hits.path(0).ends_with(b"sub/abi_two.txt"));
        fixture.record_open(hits.path(0));
        let recents = fixture.search(8, b"");
        assert_eq!(recents.items.len(), 2);
        assert_eq!(recents.path(0), hits.path(0));
        let mut info = MaybeUninit::<FinditFileInfo>::uninit();
        // SAFETY: Fixture retains the handle; info is writable output storage.
        unsafe {
            assert_eq!(
                findit_engine_file_info(fixture.engine, 4, info.as_mut_ptr()),
                FinditErr::Ok
            );
            let mut info = info.assume_init();
            assert!(!info.path.is_null());
            findit_file_info_free(&mut info);
            assert_eq!(
                findit_engine_file_info(fixture.engine, 4000, &mut info),
                FinditErr::NotFound
            );
        }
    }

    // engine/src/engine_test.zig:693
    #[test]
    fn w1_c_c_abi_v2_hits_fields() {
        let _serial = serial();
        let fixture = Fixture::new(&["src/foo/bar.rs", "other.txt"]);
        fixture.ready();
        let hits = fixture.search(1, b"src bar ext:rs size:bogus");
        assert_eq!(hits.atom_count, 2);
        assert_eq!(hits.filter_error, 16);
        assert_eq!(hits.spans.len(), 2);
        assert_eq!(hits.items[0].match_mask, 3);
        assert_eq!(hits.spans[hits.items[0].spans_off as usize].atom, 0);
    }

    // engine/src/engine_test.zig:641-648 (ABI portion of scope/bookmark test).
    #[test]
    fn w1_c_scope_abi_entry_point_and_clear() {
        let _serial = serial();
        let fixture = Fixture::new(&["p1/x.txt", "p2/deep/y.txt", "top.txt"]);
        fixture.ready();
        let scope = CString::new(fixture.path("p1")).unwrap();
        assert_eq!(
            // SAFETY: Fixture retains the handle; scope is a live C string.
            unsafe { findit_engine_set_scope(fixture.engine, scope.as_ptr()) },
            FinditErr::Ok
        );
        let hits = fixture.search(1, b"txt");
        assert_eq!(hits.items.len(), 1);
        assert!(hits.path(0).ends_with(b"p1/x.txt"));
        assert_eq!(
            // SAFETY: NULL clears the scope of the live engine.
            unsafe { findit_engine_set_scope(fixture.engine, ptr::null()) },
            FinditErr::Ok
        );
        assert_eq!(fixture.search(2, b"txt").items.len(), 3);
    }

    #[test]
    fn invalid_utf8_flows_through_as_bytes_and_null_nonempty_buffers_are_rejected() {
        let _serial = serial();
        // abi.zig never validates UTF-8: a query of raw bytes runs (callback
        // fires once, no error); only NULL-with-length is an argument error.
        let fixture = Fixture::new(&["one.txt"]);
        fixture.ready();
        let invalid = [0xffu8, 0xfe, b'o', b'n', b'e'];
        let mut collected = Collected::default();
        let user = (&mut collected as *mut Collected).cast();
        // SAFETY: The buffer is live for the call; the NULL case passes no buffer.
        unsafe {
            assert_eq!(
                findit_engine_search(
                    fixture.engine,
                    1,
                    invalid.as_ptr().cast(),
                    invalid.len(),
                    Some(collect),
                    user,
                ),
                FinditErr::Ok
            );
            assert_eq!(collected.calls, 1);
            assert_eq!(
                findit_engine_search(fixture.engine, 2, ptr::null(), 1, Some(collect), user),
                FinditErr::InvalidArg
            );
            assert_eq!(collected.calls, 1);
        }
    }

    type LogMessages = Mutex<Vec<(FinditLogLevel, Vec<u8>)>>;

    unsafe extern "C" fn log_callback(
        user: *mut c_void,
        level: FinditLogLevel,
        text: *const c_char,
    ) {
        let _ = boundary("test log callback", || {
            // SAFETY: The registering test keeps this mutex live and the log
            // adapter supplies a NUL-terminated callback-lifetime message.
            unsafe {
                let messages = &*user.cast::<LogMessages>();
                messages
                    .lock()
                    .unwrap()
                    .push((level, CStr::from_ptr(text).to_bytes().to_vec()));
            }
            Ok(())
        });
    }

    #[test]
    fn export_panic_returns_io_and_logs_without_unwinding() {
        let _serial = serial();
        let messages = LogMessages::default();
        let _clear = ClearCallbacks;
        // SAFETY: messages outlives callback registration and is synchronized.
        unsafe {
            findit_set_log_cb(
                Some(log_callback),
                (&messages as *const LogMessages).cast_mut().cast(),
            );
            PANIC_EXPORT.with(|injection| injection.set(Some("findit_engine_status")));
            assert_eq!(
                findit_engine_status(ptr::null_mut(), ptr::null_mut()),
                FinditErr::Io
            );
            let messages = messages.lock().unwrap();
            assert_eq!(messages.len(), 1);
            assert_eq!(messages[0].0, FinditLogLevel::Error);
            assert!(messages[0].1.ends_with(b"findit_engine_status panicked"));
        }
    }

    #[test]
    fn log_callback_truncates_to_zig_stack_buffer() {
        let _serial = serial();
        let messages = LogMessages::default();
        let _clear = ClearCallbacks;
        // SAFETY: messages outlives the synchronized callback registration.
        unsafe {
            findit_set_log_cb(
                Some(log_callback),
                (&messages as *const LogMessages).cast_mut().cast(),
            );
        }
        log::log(log::Level::Warn, format_args!("{}", "x".repeat(2048)));
        let messages = messages.lock().unwrap();
        assert_eq!(messages[0].0, FinditLogLevel::Warn);
        assert_eq!(messages[0].1, vec![b'x'; 1023]);
    }

    unsafe extern "C" fn status_counter(user: *mut c_void, status: *const FinditStatus) {
        let _ = boundary("test status callback", || {
            if !status.is_null() {
                // SAFETY: The test retains its AtomicUsize until free joins.
                unsafe { &*user.cast::<AtomicUsize>() }.fetch_add(1, Ordering::Relaxed);
            }
            Ok(())
        });
    }

    #[test]
    fn status_callback_stops_before_engine_free_returns() {
        let _serial = serial();
        let calls = AtomicUsize::new(0);
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("one.txt"), b"one").unwrap();
        let fixture = Fixture::start(
            root,
            Some(status_counter),
            (&calls as *const AtomicUsize).cast_mut().cast(),
        );
        fixture.ready();
        drop(fixture);
        let after_free = calls.load(Ordering::Relaxed);
        assert!(after_free > 0);
        std::thread::sleep(Duration::from_millis(10));
        assert_eq!(calls.load(Ordering::Relaxed), after_free);
    }

    unsafe extern "C" fn embed_callback(
        user: *mut c_void,
        _text: *const c_char,
        _len: usize,
        out: *mut c_float,
        dim: usize,
    ) -> c_int {
        boundary("test embed callback", || {
            // SAFETY: The embedding adapter supplies dim writable floats;
            // the test retains the atomic through unregistration.
            unsafe {
                (&*user.cast::<AtomicUsize>()).fetch_add(1, Ordering::Relaxed);
                let output = std::slice::from_raw_parts_mut(out, dim);
                output.fill(0.0);
                output[0] = 2.0;
            }
            Ok(0)
        })
        .unwrap_or(1)
    }

    #[test]
    fn embed_callback_registration_dimension_and_normalization() {
        let _serial = serial();
        let calls = AtomicUsize::new(0);
        let _clear = ClearCallbacks;
        // SAFETY: calls stays valid until the callback is unregistered.
        unsafe {
            findit_set_embed_cb(None, ptr::null_mut(), 0);
            assert_eq!(findit_semantic_available(), 0);
            findit_set_embed_cb(
                Some(embed_callback),
                (&calls as *const AtomicUsize).cast_mut().cast(),
                8,
            );
            assert_eq!(findit_semantic_available(), 1);
            let mut vector = [0.0f32; 8];
            semantic::embed(b"hello", &mut vector).unwrap();
            assert_eq!(vector[0], 1.0);
            assert_eq!(calls.load(Ordering::Relaxed), 1);
            findit_set_embed_cb(Some(embed_callback), ptr::null_mut(), 0);
            assert_eq!(findit_semantic_available(), 0);
            findit_set_embed_cb(None, ptr::null_mut(), 8);
            assert_eq!(findit_semantic_available(), 0);
        }
    }

    #[test]
    fn semantic_stats_counts_database_wal_and_shm_without_open_store() {
        let _serial = serial();
        let root = tempfile::tempdir().unwrap();
        let support = tempfile::tempdir().unwrap();
        std::fs::create_dir(support.path().join("index")).unwrap();
        for (name, len) in [
            ("semantic.sqlite", 11),
            ("semantic.sqlite-wal", 13),
            ("semantic.sqlite-shm", 17),
        ] {
            std::fs::write(support.path().join("index").join(name), vec![0u8; len]).unwrap();
        }
        let options = Options {
            roots: vec![root.path().as_os_str().as_bytes().to_vec()],
            app_support_dir: Some(support.path().as_os_str().as_bytes().to_vec()),
            ..Options::default()
        };
        let engine = Engine::create(options).unwrap();
        let handle = Arc::into_raw(engine).cast_mut().cast::<FinditEngine>();
        let mut vectors = u32::MAX;
        let mut bytes = u64::MAX;
        // SAFETY: This test owns the same leaked Arc handle used by engine_new.
        unsafe {
            assert_eq!(
                findit_semantic_stats(handle, &mut vectors, &mut bytes),
                FinditErr::Ok
            );
            assert_eq!(vectors, 0);
            assert_eq!(bytes, 41);
            assert_eq!(
                findit_semantic_stats(handle, ptr::null_mut(), ptr::null_mut()),
                FinditErr::Ok
            );
            findit_engine_free(handle);
        }
    }

    #[test]
    fn staticlib_symbols_match_zig_exports_when_artifact_exists() {
        let _serial = serial();
        let executable = std::env::current_exe().unwrap();
        let deps = executable.parent().unwrap();
        let profile = deps.parent().unwrap();
        let library = std::env::var_os("FINDIT_STATICLIB")
            .map(PathBuf::from)
            .or_else(|| {
                [profile.join("libfindit.a"), deps.join("libfindit.a")]
                    .into_iter()
                    .find(|path| path.is_file())
            });
        let Some(library) = library else {
            eprintln!("skipping staticlib symbols: build -p findit-ffi first");
            return;
        };
        if !library.is_file() {
            eprintln!(
                "skipping staticlib symbols: {} is absent",
                library.display()
            );
            return;
        }
        let nm = std::env::var_os("NM").map(PathBuf::from).or_else(|| {
            // Fat-LTO archives require a bitcode reader matching rustc's LLVM.
            // Keep dylib coverage when the optional LLVM tools are unavailable.
            let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
            let sysroot = std::process::Command::new(&rustc)
                .args(["--print", "sysroot"])
                .output()
                .expect("rustc must report its sysroot for symbol-tool selection");
            assert!(
                sysroot.status.success(),
                "rustc --print sysroot failed: {}",
                String::from_utf8_lossy(&sysroot.stderr)
            );
            let version = std::process::Command::new(&rustc)
                .arg("-vV")
                .output()
                .expect("rustc must report its host for symbol-tool selection");
            assert!(
                version.status.success(),
                "rustc -vV failed: {}",
                String::from_utf8_lossy(&version.stderr)
            );
            let version = std::str::from_utf8(&version.stdout).expect("rustc version is UTF-8");
            let host = version
                .lines()
                .find_map(|line| line.strip_prefix("host: "))
                .expect("rustc -vV includes its host triple");
            let sysroot = std::str::from_utf8(&sysroot.stdout).expect("rustc sysroot is UTF-8");
            let matched = Path::new(sysroot.trim())
                .join("lib/rustlib")
                .join(host)
                .join("bin")
                .join(format!("llvm-nm{}", std::env::consts::EXE_SUFFIX));
            if matched.is_file() {
                Some(matched)
            } else {
                eprintln!(
                    "skipping staticlib symbols: matching tool {} is absent",
                    matched.display()
                );
                None
            }
        });
        let Some(nm) = nm else {
            return;
        };
        assert_export_symbols(&nm, &library);
    }

    fn assert_export_symbols(nm: &Path, library: &Path) {
        let output = std::process::Command::new(nm)
            .arg("-g")
            .arg(library)
            .output()
            .unwrap_or_else(|error| panic!("cannot run {}: {error}", nm.display()));
        assert!(
            output.status.success(),
            "{} {} failed: {}",
            nm.display(),
            library.display(),
            String::from_utf8_lossy(&output.stderr)
        );
        let actual: BTreeSet<String> = String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| {
                let mut fields = line.split_whitespace().rev();
                let symbol = fields.next()?.trim_start_matches('_');
                let kind = fields.next()?;
                (kind != "U" && symbol.starts_with("findit_")).then(|| symbol.to_owned())
            })
            .collect();
        let expected: BTreeSet<String> = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../include/findit.exports"),
        )
        .unwrap()
        .lines()
        .map(|line| line.trim().trim_start_matches('_').to_owned())
        .filter(|line| !line.is_empty())
        .collect();
        // The frozen 24 v5 calls plus the additive Mac 2.0 findit_engine_live_service.
        assert_eq!(expected.len(), 25);
        assert!(expected.contains("findit_engine_live_service"));
        assert_eq!(actual, expected);
    }
}
