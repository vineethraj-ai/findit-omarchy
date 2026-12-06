//! Dynamic Objective-C helper bridges and per-session stdio ownership.
//! The Objective-C sources remain unchanged; only these FFI calls are unsafe.
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::fs::File;
use std::io;
use std::os::fd::FromRawFd;
use std::os::unix::ffi::OsStrExt;
use std::sync::{Arc, Mutex, OnceLock};

type Worker = fn(Vec<Vec<u8>>) -> i32;
type ServiceMain = unsafe extern "C" fn(c_int, *const *const c_char) -> c_int;
type Serve = unsafe extern "C" fn(ServiceMain);
type Dimension = unsafe extern "C" fn(*const c_char) -> usize;
type Embed = unsafe extern "C" fn(*mut c_void, *const u8, usize, *mut f32, usize) -> c_int;
type Acquire = unsafe extern "C" fn(*const u8, usize) -> c_int;
type Release = unsafe extern "C" fn();
static WORKER: OnceLock<Worker> = OnceLock::new();
// The unchanged bridge owns mutable process-global model/bookmark objects.
// Serialize its stateful calls even when a safe callback is shared across threads.
static BRIDGE_STATE: Mutex<()> = Mutex::new(());

struct Library {
    handle: *mut c_void,
}
// SAFETY: this handle is immutable after dlopen, the dynamic loader is
// thread-safe, and every function pointer is used only while an Arc owns it.
unsafe impl Send for Library {}
// SAFETY: same ownership invariant; lookups do not mutate the Rust wrapper.
unsafe impl Sync for Library {}
impl Library {
    fn near_executable() -> io::Result<Arc<Self>> {
        let executable = std::env::current_exe()?;
        let path = executable
            .parent()
            .ok_or_else(|| io::Error::other("missing executable directory"))?
            .join("libfindit-embedding.dylib");
        let path = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| io::Error::other("invalid bridge path"))?;
        // SAFETY: path is NUL-terminated. The successful handle is owned by this
        // Arc and closed once after every callback/bridge reference is dropped.
        let handle = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if handle.is_null() {
            return Err(io::Error::other("embedding bridge unavailable"));
        }
        Ok(Arc::new(Self { handle }))
    }
    fn symbol(&self, name: &CStr) -> *mut c_void {
        // SAFETY: handle is live and name is NUL-terminated; missing symbols
        // are returned as NULL, never invoked or transmuted by themselves.
        unsafe { libc::dlsym(self.handle, name.as_ptr()) }
    }
}
impl Drop for Library {
    fn drop(&mut self) {
        // SAFETY: this is the final Arc owner; callbacks retain their own Arc.
        unsafe {
            libc::dlclose(self.handle);
        }
    }
}
macro_rules! optional_symbol {
    ($library:expr,$name:expr,$ty:ty) => {{
        let pointer = $library.symbol($name);
        if pointer.is_null() {
            None
        } else {
            // SAFETY: these fixed names and C signatures are defined by the
            // unchanged helper_embedding.m/helper_xpc.m sources we build.
            Some(unsafe { std::mem::transmute::<*mut c_void, $ty>(pointer) })
        }
    }};
}

pub struct Bridge {
    library: Arc<Library>,
}
pub struct AccessGuard {
    library: Arc<Library>,
    release: Release,
}
pub type EmbedCallback = Arc<dyn Fn(&[u8], &mut [f32]) -> bool + Send + Sync>;
pub struct Model {
    pub dimension: usize,
    pub embed: EmbedCallback,
}
impl Bridge {
    pub fn near_executable() -> io::Result<Self> {
        Library::near_executable().map(|library| Self { library })
    }
    pub fn acquire(&self, bookmarks: &[String]) -> io::Result<AccessGuard> {
        let acquire = optional_symbol!(self.library, c"findit_helper_access_bookmark", Acquire)
            .ok_or_else(|| io::Error::other("folder-access bridge unavailable"))?;
        let release = optional_symbol!(self.library, c"findit_helper_release_access", Release)
            .ok_or_else(|| io::Error::other("folder-access bridge unavailable"))?;
        let guard = AccessGuard {
            library: self.library.clone(),
            release,
        };
        for bookmark in bookmarks {
            let result = {
                let _state = BRIDGE_STATE.lock().unwrap();
                // SAFETY: the C bridge borrows exactly these readable bytes.
                // Its global bookmark array cannot be mutated concurrently.
                unsafe { acquire(bookmark.as_ptr(), bookmark.len()) }
            };
            if result != 0 {
                return Err(io::Error::other("could not access a selected folder"));
            }
        }
        Ok(guard)
    }
    pub fn model(&self, support: &[u8]) -> Option<Model> {
        let dimension = optional_symbol!(
            self.library,
            c"findit_helper_embedding_dimension",
            Dimension
        )?;
        let embed = optional_symbol!(self.library, c"findit_helper_embed", Embed)?;
        let support = CString::new(support).ok()?;
        let dimension = {
            let _state = BRIDGE_STATE.lock().unwrap();
            // SAFETY: the C function borrows a NUL-terminated path. No embed or
            // other initialization can read its global model during replacement.
            unsafe { dimension(support.as_ptr()) }
        };
        if dimension == 0 {
            return None;
        }
        let library = self.library.clone();
        Some(Model {
            dimension,
            embed: Arc::new(move |text, out| {
                let _keep_alive = &library;
                let _state = BRIDGE_STATE.lock().unwrap();
                // SAFETY: the model export borrows text and writes at most out.len()
                // floats, the dimension passed here. Its image stays owned by the
                // captured Arc; BRIDGE_STATE excludes global model replacement.
                unsafe {
                    embed(
                        std::ptr::null_mut(),
                        text.as_ptr(),
                        text.len(),
                        out.as_mut_ptr(),
                        out.len(),
                    ) == 0
                }
            }),
        })
    }
}
impl Drop for AccessGuard {
    fn drop(&mut self) {
        let _keep_alive = &self.library;
        let _state = BRIDGE_STATE.lock().unwrap();
        // SAFETY: release belongs to the retained image, takes no pointers, and
        // BRIDGE_STATE excludes concurrent bookmark-array mutation.
        unsafe {
            (self.release)();
        }
    }
}

unsafe extern "C" fn service_main(argc: c_int, argv: *const *const c_char) -> c_int {
    std::panic::catch_unwind(|| {
        if argc < 1 {
            return 2;
        }
        // SAFETY: helper_xpc.m provides argc valid pointers to NUL-terminated
        // NSString UTF8 buffers, retaining their NSArray until this call ends.
        let arguments = unsafe { std::slice::from_raw_parts(argv, argc as usize) };
        let arguments = arguments
            .iter()
            .skip(1)
            .map(|&argument| {
                // SAFETY: each argument is a live NUL-terminated C string as above;
                // copy it before returning to the Objective-C owner's frame.
                unsafe { CStr::from_ptr(argument) }.to_bytes().to_vec()
            })
            .collect();
        WORKER.get().expect("worker installed before serving")(arguments)
    })
    .unwrap_or(1)
}

pub fn serve_xpc(worker: Worker) -> io::Result<()> {
    let library = Library::near_executable()?;
    let serve = optional_symbol!(library, c"findit_helper_xpc_run", Serve)
        .ok_or_else(|| io::Error::other("MissingXPCBridge"))?;
    WORKER
        .set(worker)
        .map_err(|_| io::Error::other("XPC worker already installed"))?;
    // SAFETY: service_main has exactly FinditHelperMain's C ABI, catches panics,
    // and copies argv within the native lifetime. The image and callback remain
    // live throughout dispatch_main and all serialized helper sessions.
    unsafe {
        serve(service_main);
    }
    Ok(())
}

/// Fresh descriptors/buffers per NSXPC session: Rust's process-global Stdin
/// buffer must not retain bytes from the preceding pipe after bridge dup2.
pub fn stdio() -> io::Result<(File, File)> {
    fn duplicate(fd: c_int) -> io::Result<File> {
        // SAFETY: fcntl observes a conventional standard descriptor and creates
        // a new owned descriptor, never taking ownership of stdio itself.
        let owned = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3) };
        if owned < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: successful fcntl returned a fresh owned descriptor; File now
        // closes it exactly once, including a later duplicate's error path.
        Ok(unsafe { File::from_raw_fd(owned) })
    }
    Ok((
        duplicate(libc::STDIN_FILENO)?,
        duplicate(libc::STDOUT_FILENO)?,
    ))
}

#[derive(Debug)]
pub struct LineTooLong;
impl std::fmt::Display for LineTooLong {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("StreamTooLong")
    }
}
impl std::error::Error for LineTooLong {}

/// Error tags used by the native CLI/helper rather than platform prose.
pub fn io_error_name(error: &io::Error) -> &'static str {
    if error
        .get_ref()
        .is_some_and(|inner| inner.is::<LineTooLong>())
    {
        return "StreamTooLong";
    }
    match error.kind() {
        io::ErrorKind::NotFound => "FileNotFound",
        io::ErrorKind::PermissionDenied => "AccessDenied",
        io::ErrorKind::NotADirectory => "NotDir",
        io::ErrorKind::IsADirectory => "IsDir",
        io::ErrorKind::OutOfMemory => "OutOfMemory",
        io::ErrorKind::UnexpectedEof => "EndOfStream",
        io::ErrorKind::BrokenPipe => "BrokenPipe",
        io::ErrorKind::WouldBlock => "WouldBlock",
        _ => match error.raw_os_error() {
            Some(libc::EIO) => "InputOutput",
            Some(libc::EMFILE) => "ProcessFdQuotaExceeded",
            Some(libc::ENFILE) => "SystemFdQuotaExceeded",
            Some(libc::ENAMETOOLONG) => "NameTooLong",
            Some(libc::ELOOP) => "SymLinkLoop",
            _ => "Unexpected",
        },
    }
}
