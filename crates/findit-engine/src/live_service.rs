//! M2-090: live shared-index service.
//!
//! The process that owns an engine (Findit.app: the single writer holding
//! `writer.lock`) serves that engine's *current in-memory* index to local
//! clients — the `findit` CLI, the MCP adapter, plugins — over a Unix domain
//! socket, by default `$XDG_RUNTIME_DIR/findit/live-index.sock`.
//!
//! Security: the socket's directory is forced to 0700 and the socket itself is
//! created 0600 (bound under a private temporary name, chmod'ed, then renamed
//! into place). Every accepted connection's peer effective UID must equal this
//! process's (`getpeereid`); other users are refused before any request is
//! read. The service is read-only: there is no method that changes the index.
//!
//! Protocol: newline-delimited JSON, the findit-rpc v1 schema extended
//! compatibly (see docs/INDEX-API.md "Live shared-index service"). Requests
//! carry `version` (protocol major), increasing `id`s, `method`, and optional
//! fields. An unknown major is refused with `unsupported_version`; unknown
//! optional fields are tolerated and echoed in `ignored_fields`.
use crate::engine::{Engine, RequestOverrides};
use crate::status::IndexState;
use serde_json::{Map, Value, json};
use std::io::{self, BufRead, BufReader, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const PROTOCOL_MAJOR: u64 = 1;
/// Minor 0 is the original findit-rpc stdio schema; minor 1 adds the live
/// socket fields (roots, budgets, freshness, snippets, preview_text, hello).
pub const PROTOCOL_MINOR: u64 = 1;
pub const SOCKET_NAME: &str = "live-index.sock";
pub const MAX_CLIENTS: usize = 16;
/// LS-2: a connection with no request in flight and no bytes received for
/// this long is closed (`idle_timeout`), so idle clients cannot hold slots.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// LS-2: once a request line has started it must end (newline) within this
/// long, or the connection is closed (`request_timeout`).
pub const LINE_TIMEOUT: Duration = Duration::from_secs(10);
pub const LINE_MAX: usize = 64 * 1024;
pub const QUERY_MAX: usize = 4096;
pub const LIMIT_MAX: u64 = 1000;
pub const LIMIT_DEFAULT: u64 = 50;
/// A search re-fetches at most this many times `limit` engine hits to make up
/// for hits it must omit (rfrust L4).
pub const FETCH_FACTOR: u64 = 8;
pub const ROOTS_MAX: usize = 16;
pub const BUDGET_DEFAULT: u64 = 1 << 20;
pub const BUDGET_MIN: u64 = 1024;
pub const BUDGET_MAX: u64 = 4 << 20;
pub const PREVIEW_DEFAULT: u64 = 64 * 1024;
/// macOS `sockaddr_un.sun_path` holds 104 bytes including the NUL.
pub const SOCKET_PATH_MAX: usize = 103;
const KNOWN_FIELDS: &[&str] = &[
    "version",
    "minor",
    "id",
    "method",
    "query",
    "limit",
    "cancel_id",
    "roots",
    "exclude_sensitive",
    "max_bytes",
    "path",
    "client",
];
const METHODS: &[&str] = &[
    "hello",
    "status",
    "search",
    "snippets",
    "preview_text",
    "cancel",
];

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis().min(u64::MAX as u128) as u64)
}

fn state_name(state: IndexState) -> &'static str {
    match state {
        IndexState::Cold => "cold",
        IndexState::Loading => "loading",
        IndexState::Ready => "ready",
        IndexState::Walking => "walking",
        IndexState::Refreshing => "refreshing",
        IndexState::Error => "err",
    }
}

/// Freshness of the served index: generation, last filesystem event, and
/// whether a walk/rescan is in progress (results may be incomplete).
pub fn freshness(engine: &Engine, started_ms: u64) -> Value {
    let st = engine.status();
    let scanning = matches!(
        st.state,
        IndexState::Loading | IndexState::Walking | IndexState::Refreshing
    ) || engine.walk_active.load(Ordering::Acquire) != 0
        || st.pending_live_ops != 0;
    json!({
        "source": "live",
        "generation": st.snapshot_gen,
        "delta_ops": st.delta_ops,
        "last_fsevent_ms": st.last_fsevent_ms,
        "scanning": scanning,
        "state": state_name(st.state),
        "watching": engine.watcher.is_watching(),
        "pending_live_ops": st.pending_live_ops,
        "files": st.file_count,
        "server_started_ms": started_ms,
        "now_ms": now_ms(),
    })
}

/// rfrust item 5: what one running service offers beyond search, status and
/// snippets. Raw file text (`preview_text`) is off unless the owner turns it
/// on: any same-user process can connect, and the serving process may read
/// files under privacy grants (TCC) that the client itself does not have.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ServiceOptions {
    pub limits: Limits,
    /// Serve `preview_text` (bounded, redacted file text). Default `false`.
    pub preview_text: bool,
}

impl ServiceOptions {
    /// Parses the C ABI `socket_path` argument of `findit_engine_live_service`:
    /// either a plain absolute path (previews off, the original form) or a
    /// JSON object `{"socket": "<absolute path>", "preview_text": <bool>}`
    /// (unknown keys ignored). The forms are told apart by the first byte: an
    /// absolute path starts with `/`, an object with `{`.
    pub fn parse_start_argument(arg: &[u8]) -> Result<(PathBuf, Self), &'static str> {
        use std::os::unix::ffi::OsStrExt;
        if arg.first() != Some(&b'{') {
            return Ok((
                PathBuf::from(std::ffi::OsStr::from_bytes(arg)),
                Self::default(),
            ));
        }
        let value: Value = serde_json::from_slice(arg).map_err(|_| "options are not JSON")?;
        let object = value.as_object().ok_or("options are not an object")?;
        let socket = object
            .get("socket")
            .and_then(Value::as_str)
            .ok_or("options need a socket path")?;
        let preview_text = match object.get("preview_text") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(on)) => *on,
            Some(_) => return Err("preview_text must be a boolean"),
        };
        Ok((
            PathBuf::from(socket),
            Self {
                limits: Limits::default(),
                preview_text,
            },
        ))
    }
}

/// Per-service connection limits. [`start`] uses [`Limits::default`];
/// tests shorten the deadlines through [`start_with_limits`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Concurrent connections; one more is refused with `busy`.
    pub max_clients: usize,
    /// Close a connection idle (no request in flight, no bytes) this long.
    pub idle_timeout: Duration,
    /// Close a connection whose started request line is not finished in time.
    pub line_timeout: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_clients: MAX_CLIENTS,
            idle_timeout: IDLE_TIMEOUT,
            line_timeout: LINE_TIMEOUT,
        }
    }
}

impl Limits {
    /// How often a blocked read wakes to check the deadlines.
    fn tick(&self) -> Duration {
        (self.idle_timeout.min(self.line_timeout) / 4)
            .clamp(Duration::from_millis(10), Duration::from_millis(250))
    }
}

/// The default socket for an app-support directory.
pub fn socket_path(app_support: &Path) -> PathBuf {
    app_support.join(SOCKET_NAME)
}

struct Client {
    stream: UnixStream,
    active: Arc<Mutex<Option<Arc<AtomicU64>>>>,
    thread: JoinHandle<()>,
}

struct Inner {
    path: PathBuf,
    identity: (u64, u64),
    stop: AtomicBool,
    wake: Mutex<UnixStream>,
    clients: Mutex<Vec<Client>>,
    engine: Weak<Engine>,
    started_ms: u64,
    limits: Limits,
    preview_text: bool,
}

/// A running server. Dropping or [`LiveService::stop`] closes every client,
/// cancels their requests, and removes the socket file if it is still ours.
pub struct LiveService {
    inner: Arc<Inner>,
    accept: Option<JoinHandle<()>>,
}

impl LiveService {
    pub fn path(&self) -> &Path {
        &self.inner.path
    }

    pub fn client_count(&self) -> usize {
        let mut clients = self.inner.clients.lock().unwrap();
        clients.retain(|c| !c.thread.is_finished());
        clients.len()
    }

    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        let Some(accept) = self.accept.take() else {
            return;
        };
        self.inner.stop.store(true, Ordering::Release);
        let _ = self.inner.wake.lock().unwrap().write_all(b"x");
        let _ = accept.join();
        let clients = std::mem::take(&mut *self.inner.clients.lock().unwrap());
        for client in &clients {
            if let Some(token) = client.active.lock().unwrap().as_ref() {
                token.store(1, Ordering::Release);
            }
            let _ = client.stream.shutdown(std::net::Shutdown::Both);
        }
        for client in clients {
            let _ = client.thread.join();
        }
        // Remove only the socket we created: a successor may already own the path.
        if let Ok(meta) = std::fs::symlink_metadata(&self.inner.path)
            && (meta.dev(), meta.ino()) == self.inner.identity
        {
            let _ = std::fs::remove_file(&self.inner.path);
        }
    }
}

impl Drop for LiveService {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn prepare_directory(dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let meta = std::fs::symlink_metadata(dir)?;
    if !meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "socket directory is not a directory",
        ));
    }
    if meta.uid() != findit_sys::peer::effective_uid() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "socket directory is owned by another user",
        ));
    }
    if meta.mode() & 0o077 != 0 {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Removes a stale socket left by a crashed server. A live server is replaced
/// only when `takeover` (the caller owns the index writer lock, so the other
/// server cannot be the legitimate owner); otherwise `AddrInUse`.
fn clear_existing(path: &Path, takeover: bool) -> io::Result<()> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if !meta.file_type().is_socket() || meta.uid() != findit_sys::peer::effective_uid() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "socket path exists and is not this user's socket",
        ));
    }
    if UnixStream::connect(path).is_ok() && !takeover {
        return Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            "another live index server is running",
        ));
    }
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Starts serving `engine` at `path`, replacing any service this engine was
/// already running, with default [`ServiceOptions`] (no `preview_text`).
/// Errors leave no socket behind.
pub fn start(engine: &Arc<Engine>, path: &Path) -> io::Result<()> {
    start_with_options(engine, path, ServiceOptions::default())
}

/// [`start`] with explicit connection limits (`max_clients` at least 1).
pub fn start_with_limits(engine: &Arc<Engine>, path: &Path, limits: Limits) -> io::Result<()> {
    start_with_options(
        engine,
        path,
        ServiceOptions {
            limits,
            ..ServiceOptions::default()
        },
    )
}

/// [`start`] with explicit [`ServiceOptions`].
pub fn start_with_options(
    engine: &Arc<Engine>,
    path: &Path,
    options: ServiceOptions,
) -> io::Result<()> {
    let limits = options.limits;
    if limits.max_clients == 0 || limits.idle_timeout.is_zero() || limits.line_timeout.is_zero() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "live service limits must be positive",
        ));
    }
    use std::os::unix::ffi::OsStrExt;
    if !path.is_absolute() || path.as_os_str().as_bytes().len() > SOCKET_PATH_MAX {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "socket path must be absolute and at most 103 bytes",
        ));
    }
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    let previous = engine.live_service.lock().unwrap().take();
    if let Some(previous) = previous {
        previous.stop();
    }
    prepare_directory(dir)?;
    let takeover = engine.writer_lock.lock().unwrap().is_some();
    clear_existing(path, takeover)?;
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let tmp = dir.join(format!(
        ".live-{}-{}.tmp",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_file(&tmp);
    let listener = UnixListener::bind(&tmp)?;
    let placed = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))
        .and_then(|()| std::fs::rename(&tmp, path));
    if let Err(e) = placed {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    let meta = std::fs::symlink_metadata(path)?;
    listener.set_nonblocking(true)?;
    let (wake_rx, wake_tx) = UnixStream::pair()?;
    let inner = Arc::new(Inner {
        path: path.to_path_buf(),
        identity: (meta.dev(), meta.ino()),
        stop: AtomicBool::new(false),
        wake: Mutex::new(wake_tx),
        clients: Mutex::new(Vec::new()),
        engine: Arc::downgrade(engine),
        started_ms: now_ms(),
        limits,
        preview_text: options.preview_text,
    });
    let accept_inner = Arc::clone(&inner);
    let accept = std::thread::Builder::new()
        .name("findit-live-accept".into())
        .spawn(move || accept_loop(&accept_inner, &listener, &wake_rx))?;
    crate::log_info!(
        "live index service at {} (preview_text {})",
        path.display(),
        if options.preview_text { "on" } else { "off" }
    );
    *engine.live_service.lock().unwrap() = Some(LiveService {
        inner,
        accept: Some(accept),
    });
    Ok(())
}

/// Stops the engine's service, if any.
pub fn stop(engine: &Engine) {
    let service = engine.live_service.lock().unwrap().take();
    if let Some(service) = service {
        service.stop();
    }
}

fn refuse(mut stream: UnixStream, code: &str) {
    let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
    let line = json!({"version":PROTOCOL_MAJOR,"minor":PROTOCOL_MINOR,"id":0,"error":code});
    let _ = writeln!(stream, "{line}");
}

fn accept_loop(inner: &Arc<Inner>, listener: &UnixListener, wake: &UnixStream) {
    let fds = [listener.as_raw_fd(), wake.as_raw_fd()];
    while !inner.stop.load(Ordering::Acquire) {
        let ready = match findit_sys::peer::poll_readable(&fds, -1) {
            Ok(ready) => ready,
            Err(e) => {
                crate::log_err!("live index poll failed: {e}");
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
        };
        if inner.stop.load(Ordering::Acquire) {
            break;
        }
        if !ready[0] {
            continue;
        }
        let stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
            Err(e) => {
                crate::log_warn!("live index accept failed: {e}");
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
        };
        if stream.set_nonblocking(false).is_err() {
            continue;
        }
        match findit_sys::peer::peer_uid(stream.as_raw_fd()) {
            Ok(uid) if uid == findit_sys::peer::effective_uid() => {}
            _ => {
                crate::log_warn!("live index refused a connection from another user");
                refuse(stream, "permission_denied");
                continue;
            }
        }
        let mut clients = inner.clients.lock().unwrap();
        clients.retain(|c| !c.thread.is_finished());
        if clients.len() >= inner.limits.max_clients {
            drop(clients);
            refuse(stream, "busy");
            continue;
        }
        let Ok(shutdown_handle) = stream.try_clone() else {
            continue;
        };
        let active = Arc::new(Mutex::new(None));
        let client_inner = Arc::clone(inner);
        let client_active = Arc::clone(&active);
        let thread = std::thread::Builder::new()
            .name("findit-live-client".into())
            .spawn(move || serve_client(&client_inner, stream, &client_active));
        match thread {
            Ok(thread) => clients.push(Client {
                stream: shutdown_handle,
                active,
                thread,
            }),
            Err(e) => crate::log_warn!("live index client thread: {e}"),
        }
    }
}

type Writer = Arc<Mutex<UnixStream>>;

fn emit(writer: &Writer, value: &Value) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(value).map_err(io::Error::other)?;
    bytes.push(b'\n');
    writer.lock().unwrap().write_all(&bytes)
}

fn reply(id: u64, mut body: Map<String, Value>) -> Value {
    body.insert("version".into(), json!(PROTOCOL_MAJOR));
    body.insert("minor".into(), json!(PROTOCOL_MINOR));
    body.insert("id".into(), json!(id));
    Value::Object(body)
}

fn error_value(id: u64, code: &str, message: &str) -> Value {
    let mut body = Map::new();
    body.insert("error".into(), json!(code));
    if !message.is_empty() {
        body.insert("message".into(), json!(message));
    }
    if code == "unsupported_version" {
        body.insert("supported_versions".into(), json!([PROTOCOL_MAJOR]));
    }
    reply(id, body)
}

/// A validated request. Unknown fields are tolerated (`ignored`).
#[derive(Debug, Default)]
pub struct Request {
    pub id: u64,
    pub method: String,
    pub query: Option<String>,
    pub limit: Option<u64>,
    pub cancel_id: Option<u64>,
    pub roots: Option<Vec<Vec<u8>>>,
    pub exclude_sensitive: bool,
    pub max_bytes: Option<u64>,
    pub path: Option<String>,
    pub ignored: Vec<String>,
}

/// Parses one request line. `Err((id, code, message))` is a protocol error
/// reply; id 0 when the request has no usable id.
pub fn parse_request(line: &[u8]) -> Result<Request, (u64, &'static str, String)> {
    let value: Value = serde_json::from_slice(line)
        .map_err(|_| (0, "invalid_request", "not a JSON object".to_string()))?;
    let Value::Object(map) = value else {
        return Err((0, "invalid_request", "not a JSON object".into()));
    };
    let id = map.get("id").and_then(Value::as_u64).unwrap_or(0);
    let version = map.get("version").and_then(Value::as_u64).ok_or((
        id,
        "invalid_request",
        "missing integer version".into(),
    ))?;
    if version != PROTOCOL_MAJOR {
        return Err((
            id,
            "unsupported_version",
            format!("protocol major {version} is not supported"),
        ));
    }
    if id == 0 || id >= (1 << 62) {
        return Err((0, "invalid_request", "id must be 1..2^62".into()));
    }
    let bad = |field: &str| (id, "invalid_request", format!("bad field {field}"));
    let method = map
        .get("method")
        .and_then(Value::as_str)
        .ok_or_else(|| bad("method"))?
        .to_string();
    let string = |field: &str| -> Result<Option<String>, (u64, &'static str, String)> {
        match map.get(field) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.clone())),
            Some(_) => Err(bad(field)),
        }
    };
    let number = |field: &str| -> Result<Option<u64>, (u64, &'static str, String)> {
        match map.get(field) {
            None | Some(Value::Null) => Ok(None),
            Some(v) => v.as_u64().map(Some).ok_or_else(|| bad(field)),
        }
    };
    let roots = match map.get("roots") {
        None | Some(Value::Null) => None,
        Some(Value::Array(items)) => {
            if items.len() > ROOTS_MAX {
                return Err(bad("roots"));
            }
            let mut roots = Vec::new();
            for item in items {
                let Some(root) = item.as_str() else {
                    return Err(bad("roots"));
                };
                if !root.starts_with('/') || root.contains('\0') || root.len() > 4096 {
                    return Err(bad("roots"));
                }
                roots.push(root.as_bytes().to_vec());
            }
            Some(roots)
        }
        Some(_) => return Err(bad("roots")),
    };
    let exclude_sensitive = match map.get("exclude_sensitive") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(bad("exclude_sensitive")),
    };
    // `minor` and `client` are informational; validate type only.
    number("minor")?;
    string("client")?;
    let mut ignored: Vec<String> = map
        .keys()
        .filter(|k| !KNOWN_FIELDS.contains(&k.as_str()))
        .take(16)
        .cloned()
        .collect();
    ignored.sort();
    Ok(Request {
        id,
        method,
        query: string("query")?,
        limit: number("limit")?,
        cancel_id: number("cancel_id")?,
        roots,
        exclude_sensitive,
        max_bytes: number("max_bytes")?,
        path: string("path")?,
        ignored,
    })
}

fn canonical_roots(roots: &[Vec<u8>]) -> Result<Vec<Vec<u8>>, String> {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    let mut out = Vec::new();
    for root in roots {
        let path = Path::new(std::ffi::OsStr::from_bytes(root));
        let real = std::fs::canonicalize(path).map_err(|_| "root not found".to_string())?;
        if !real.is_dir() {
            return Err("root is not a folder".into());
        }
        let mut bytes = real.into_os_string().into_vec();
        while bytes.len() > 1 && bytes.last() == Some(&b'/') {
            bytes.pop();
        }
        out.push(bytes);
    }
    Ok(out)
}

fn under_any(path: &[u8], roots: &[Vec<u8>]) -> bool {
    roots.iter().any(|root| {
        root.as_slice() == b"/"
            || path == root.as_slice()
            || (path.len() > root.len() && path.starts_with(root) && path[root.len()] == b'/')
    })
}

fn kind_name(kind: u32) -> &'static str {
    match kind {
        1 => "file",
        2 => "dir",
        3 => "symlink",
        4 => "package",
        _ => "unknown",
    }
}

/// Runs a search request against the engine. `token` cancels it.
pub fn run_search(engine: &Engine, request: &Request, token: &AtomicU64, started_ms: u64) -> Value {
    let id = request.id;
    let Some(query) = request.query.as_deref() else {
        return error_value(id, "missing_query", "");
    };
    let limit = request.limit.unwrap_or(LIMIT_DEFAULT);
    if query.len() > QUERY_MAX || query.contains('\0') || !(1..=LIMIT_MAX).contains(&limit) {
        return error_value(
            id,
            "invalid_query_or_limit",
            "query ≤4096 bytes, limit 1–1000",
        );
    }
    let budget = request.max_bytes.unwrap_or(BUDGET_DEFAULT);
    if !(BUDGET_MIN..=BUDGET_MAX).contains(&budget) {
        return error_value(id, "invalid_budget", "max_bytes must be 1024–4194304");
    }
    let roots = match request.roots.as_deref().map(canonical_roots).transpose() {
        Ok(roots) => roots,
        Err(message) => return error_value(id, "invalid_root", &message),
    };
    // rfrust L4: hits that cannot cross the socket (non-UTF-8 paths, secret
    // names with `exclude_sensitive`, paths outside `roots` after symlink
    // canonicalisation) used to be dropped after the engine's limit, so a
    // request could get fewer than `limit` hits while more existed. They are
    // now filtered before the limit: when the engine filled its cap and some
    // hits were dropped, it is asked again for up to FETCH_FACTOR× more.
    let mut fetch = limit;
    let (result, non_utf8, sensitive, scope, budget_truncated, hits, passing) = loop {
        let overrides = RequestOverrides {
            scopes: roots.clone(),
            // One past `fetch` tells "exactly fetch matches" from "capped".
            max_results: Some((fetch + 1) as u32),
        };
        let result = match engine.query_for_client(query.as_bytes(), &overrides, token) {
            Ok(result) => result,
            Err(_) => return error_value(id, "cancelled", ""),
        };
        let (mut non_utf8, mut sensitive, mut scope) = (0u64, 0u64, 0u64);
        let mut used = 0u64;
        let mut budget_truncated = false;
        let mut hits = Vec::new();
        let mut passing = 0u64;
        for (i, hit) in result.items.iter().enumerate() {
            let raw = result.path(i);
            let Ok(path) = std::str::from_utf8(raw) else {
                non_utf8 += 1;
                continue;
            };
            if let Some(roots) = &roots
                && !under_any(raw, roots)
            {
                scope += 1;
                continue;
            }
            if request.exclude_sensitive && findit_store::content::is_secret_name(raw) {
                sensitive += 1;
                continue;
            }
            passing += 1;
            if passing > limit || budget_truncated {
                continue;
            }
            let name = String::from_utf8_lossy(result.basename(i));
            let spans: Vec<Value> = result
                .spans_of(i)
                .iter()
                .take(64)
                .map(|s| json!({"atom":s.atom,"field":s.field,"start":s.start,"len":s.len}))
                .collect();
            let value = json!({
                "path": path, "name": name, "score": hit.score, "file_id": hit.file_id,
                "size": hit.size, "mtime_ns": hit.mtime_ns, "kind": hit.kind,
                "kind_name": kind_name(hit.kind), "flags": hit.file_flags,
                "hit_flags": hit.flags, "match_mask": hit.match_mask, "repo_id": hit.repo_id,
                "spans": spans,
            });
            let size = serde_json::to_vec(&value).map_or(0, |v| v.len() as u64 + 1);
            if used + size > budget {
                budget_truncated = true;
                continue;
            }
            used += size;
            hits.push(value);
        }
        let capped = result.items.len() as u64 > fetch;
        let omitted = non_utf8 + sensitive + scope;
        if passing < limit && capped && omitted > 0 && fetch < limit * FETCH_FACTOR {
            fetch = (fetch * 4).min(limit * FETCH_FACTOR);
            continue;
        }
        break (
            result,
            non_utf8,
            sensitive,
            scope,
            budget_truncated,
            hits,
            passing,
        );
    };
    // More matches may exist than were returned: another passing hit was
    // seen past `limit`, or the engine stopped at its cap.
    let limited = passing > limit || result.items.len() as u64 > fetch;
    if token.load(Ordering::Acquire) != 0 {
        return error_value(id, "cancelled", "");
    }
    let mut body = Map::new();
    body.insert("hits".into(), Value::Array(hits));
    body.insert("filter_error".into(), json!(result.filter_error));
    body.insert("snapshot_generation".into(), json!(result.snapshot_gen));
    body.insert("candidates".into(), json!(result.candidates));
    body.insert("scored".into(), json!(result.scored));
    body.insert("atoms".into(), json!(result.atom_count));
    body.insert("elapsed_ns".into(), json!(result.elapsed_ns));
    body.insert("omitted_non_utf8".into(), json!(non_utf8));
    body.insert("omitted_sensitive".into(), json!(sensitive));
    body.insert("omitted_scope".into(), json!(scope));
    body.insert("limit".into(), json!(limit));
    body.insert("limited".into(), json!(limited));
    body.insert("budget_truncated".into(), json!(budget_truncated));
    body.insert("state".into(), json!(state_name(engine.get_state())));
    body.insert("watching".into(), json!(engine.watcher.is_watching()));
    body.insert("freshness".into(), freshness(engine, started_ms));
    reply(id, body)
}

/// A validated file path and the request's optional scope roots.
type FileRequest = (Vec<u8>, Option<Vec<Vec<u8>>>);

fn file_request(request: &Request) -> Result<FileRequest, (&'static str, String)> {
    use std::os::unix::ffi::OsStringExt;
    let Some(path) = request.path.as_deref() else {
        return Err(("missing_path", String::new()));
    };
    if !path.starts_with('/') || path.contains('\0') || path.len() > 4096 {
        return Err(("invalid_path", "absolute path required".into()));
    }
    let roots = request
        .roots
        .as_deref()
        .map(canonical_roots)
        .transpose()
        .map_err(|m| ("invalid_root", m))?;
    let real = std::fs::canonicalize(path)
        .map_err(|_| ("not_found", String::new()))?
        .into_os_string()
        .into_vec();
    if let Some(roots) = &roots
        && !under_any(&real, roots)
    {
        return Err(("out_of_scope", "path is outside the requested roots".into()));
    }
    // Secret-named files never leave through the socket (content.rs rules).
    if findit_store::content::is_secret_name(&real) {
        return Err(("sensitive", "secret-named file refused".into()));
    }
    Ok((real, roots))
}

pub fn run_snippets(engine: &Engine, request: &Request, started_ms: u64) -> Value {
    let id = request.id;
    let (path, _) = match file_request(request) {
        Ok(v) => v,
        Err((code, message)) => return error_value(id, code, &message),
    };
    let Some(query) = request.query.as_deref() else {
        return error_value(id, "missing_query", "");
    };
    if query.is_empty() || query.len() > QUERY_MAX || query.contains('\0') {
        return error_value(id, "invalid_query_or_limit", "");
    }
    let budget = request
        .max_bytes
        .unwrap_or(BUDGET_DEFAULT)
        .clamp(BUDGET_MIN, BUDGET_MAX);
    let Some(file_id) = engine.shared.lock().unwrap().index.lookup_path(&path) else {
        return error_value(id, "not_indexed", "");
    };
    let json = match engine.content_snippets_json(file_id, query.as_bytes()) {
        Ok(json) => json,
        Err(e) => return error_value(id, "unavailable", &format!("{e:?}")),
    };
    let Ok(Value::Array(rows)) = serde_json::from_str::<Value>(&json) else {
        return error_value(id, "unavailable", "snippets are not valid UTF-8 JSON");
    };
    let mut kept = Vec::new();
    let mut used = 0u64;
    let mut budget_truncated = false;
    for row in rows.into_iter().take(20) {
        let size = serde_json::to_vec(&row).map_or(0, |v| v.len() as u64 + 1);
        if used + size > budget {
            budget_truncated = true;
            break;
        }
        used += size;
        kept.push(row);
    }
    let mut body = Map::new();
    body.insert("path".into(), json!(String::from_utf8_lossy(&path)));
    body.insert("snippets".into(), Value::Array(kept));
    body.insert("budget_truncated".into(), json!(budget_truncated));
    body.insert("freshness".into(), freshness(engine, started_ms));
    reply(id, body)
}

pub fn run_preview(engine: &Engine, request: &Request, started_ms: u64) -> Value {
    let id = request.id;
    let (path, _) = match file_request(request) {
        Ok(v) => v,
        Err((code, message)) => return error_value(id, code, &message),
    };
    let max = request.max_bytes.unwrap_or(PREVIEW_DEFAULT);
    if !(1..=crate::engine::PREVIEW_MAX_BYTES as u64).contains(&max) {
        return error_value(id, "invalid_budget", "max_bytes must be 1–262144");
    }
    match engine.preview_text(&path, max as usize) {
        Ok(preview) => {
            let mut body = Map::new();
            body.insert("path".into(), json!(String::from_utf8_lossy(&path)));
            body.insert("text".into(), json!(preview.text));
            body.insert("truncated".into(), json!(preview.truncated));
            body.insert("origin".into(), json!(preview.origin));
            body.insert("redacted".into(), json!(true));
            body.insert("freshness".into(), freshness(engine, started_ms));
            reply(id, body)
        }
        Err(crate::status::Err::NotFound) => error_value(id, "not_indexed", ""),
        Err(e) => error_value(id, "unsupported", &format!("{e:?}")),
    }
}

fn hello(engine: &Engine, id: u64, started_ms: u64, limits: &Limits, previews: bool) -> Value {
    let mut body = Map::new();
    body.insert(
        "protocol".into(),
        json!({"major":PROTOCOL_MAJOR,"minor":PROTOCOL_MINOR}),
    );
    body.insert("server".into(), json!("findit-live-index"));
    body.insert("engine_version".into(), json!(env!("CARGO_PKG_VERSION")));
    let methods: Vec<&str> = METHODS
        .iter()
        .copied()
        .filter(|m| previews || *m != "preview_text")
        .collect();
    body.insert("methods".into(), json!(methods));
    body.insert("preview_text".into(), json!(previews));
    body.insert("read_only".into(), json!(true));
    body.insert(
        "content_index".into(),
        json!(engine.shared.lock().unwrap().content.is_some()),
    );
    body.insert("content_coverage".into(), json!(coverage_name(engine)));
    body.insert(
        "limits".into(),
        json!({"line_bytes":LINE_MAX,"query_bytes":QUERY_MAX,"limit_max":LIMIT_MAX,
               "roots_max":ROOTS_MAX,"max_bytes_max":BUDGET_MAX,"clients_max":limits.max_clients,
               "idle_timeout_ms":limits.idle_timeout.as_millis() as u64,
               "line_timeout_ms":limits.line_timeout.as_millis() as u64}),
    );
    body.insert("freshness".into(), freshness(engine, started_ms));
    reply(id, body)
}

fn status(engine: &Engine, id: u64, started_ms: u64) -> Value {
    let mut body = Map::new();
    body.insert("state".into(), json!(state_name(engine.get_state())));
    body.insert(
        "files".into(),
        json!(engine.record_count.load(Ordering::Acquire)),
    );
    body.insert("watching".into(), json!(engine.watcher.is_watching()));
    body.insert(
        "snapshot_generation".into(),
        json!(engine.snapshot_gen.load(Ordering::Acquire)),
    );
    body.insert(
        "roots".into(),
        json!(
            engine
                .roots()
                .iter()
                .filter_map(|r| std::str::from_utf8(r).ok().map(str::to_string))
                .collect::<Vec<_>>()
        ),
    );
    let scopes: Vec<String> = engine
        .shared
        .lock()
        .unwrap()
        .extra
        .bookmark_names
        .iter()
        .filter_map(|n| std::str::from_utf8(n).ok().map(str::to_string))
        .collect();
    body.insert("scopes".into(), json!(scopes));
    body.insert("content_coverage".into(), json!(coverage_name(engine)));
    let content = engine.shared.lock().unwrap().content.clone();
    body.insert(
        "content_has_completed_scan".into(),
        json!(content.is_some_and(|c| c.store().has_completed_scan())),
    );
    // rfrust L4: the same keys as the snapshot `findit status`.
    body.insert("content_index".into(), json!(engine.content_index_state()));
    let offline: Vec<Value> = crate::volumes::offline_list(engine)
        .into_iter()
        .map(|(name, root, files)| {
            json!({"name": String::from_utf8_lossy(&name), "root": String::from_utf8_lossy(&root), "entries": files})
        })
        .collect();
    body.insert("offline".into(), Value::Array(offline));
    let (unreadable, sample) = engine.unreadable_dirs(20);
    body.insert("unreadable_dirs".into(), json!(unreadable));
    body.insert(
        "unreadable_sample".into(),
        json!(
            sample
                .iter()
                .map(|p| String::from_utf8_lossy(p).into_owned())
                .collect::<Vec<_>>()
        ),
    );
    body.insert("freshness".into(), freshness(engine, started_ms));
    reply(id, body)
}

/// `complete`, `partial` (an indexing run is in progress or was interrupted)
/// or `none` (no content index).
fn coverage_name(engine: &Engine) -> &'static str {
    if engine.shared.lock().unwrap().content.is_none() {
        return "none";
    }
    match engine.content_coverage() {
        Some(findit_store::content::Coverage::Partial) => "partial",
        _ => "complete",
    }
}

fn with_ignored(mut value: Value, ignored: &[String]) -> Value {
    if !ignored.is_empty()
        && let Value::Object(map) = &mut value
    {
        map.insert("ignored_fields".into(), json!(ignored));
    }
    value
}

struct Active {
    id: u64,
    token: Arc<AtomicU64>,
    thread: JoinHandle<()>,
}

/// Reads one request line (bounded by `LINE_MAX + 1` bytes) under the idle
/// and line deadlines. False: EOF, error, shutdown or a deadline (the client
/// was told which), so the connection closes.
fn read_line(
    inner: &Inner,
    reader: &mut BufReader<UnixStream>,
    line: &mut Vec<u8>,
    writer: &Writer,
    active: &Option<Active>,
    last_activity: &mut Instant,
) -> bool {
    let limits = &inner.limits;
    let mut line_started: Option<Instant> = None;
    loop {
        let before = line.len();
        let room = (LINE_MAX as u64 + 1).saturating_sub(before as u64);
        match io::Read::take(&mut *reader, room).read_until(b'\n', line) {
            Ok(n) => {
                *last_activity = Instant::now();
                return n > 0 || !line.is_empty();
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                let now = Instant::now();
                if line.len() > before {
                    *last_activity = now;
                    line_started.get_or_insert(now);
                }
                if inner.stop.load(Ordering::Acquire) {
                    return false;
                }
                if line_started.is_some_and(|t| now.duration_since(t) >= limits.line_timeout) {
                    let _ = emit(
                        writer,
                        &error_value(0, "request_timeout", "request line not finished in time"),
                    );
                    return false;
                }
                // Time spent waiting for this connection's own request does
                // not count as idle.
                if active.as_ref().is_some_and(|a| !a.thread.is_finished()) {
                    *last_activity = now;
                } else if line.is_empty()
                    && now.duration_since(*last_activity) >= limits.idle_timeout
                {
                    let _ = emit(writer, &error_value(0, "idle_timeout", "connection idle"));
                    return false;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return false,
        }
    }
}

fn serve_client(
    inner: &Arc<Inner>,
    stream: UnixStream,
    active_slot: &Arc<Mutex<Option<Arc<AtomicU64>>>>,
) {
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    // LS-2: reads wake every tick so the idle and line deadlines apply.
    if stream.set_read_timeout(Some(inner.limits.tick())).is_err() {
        return;
    }
    let Ok(write_half) = stream.try_clone() else {
        return;
    };
    let writer: Writer = Arc::new(Mutex::new(write_half));
    let mut reader = BufReader::with_capacity(16 * 1024, stream);
    let mut line = Vec::new();
    let mut last_id = 0u64;
    let mut active: Option<Active> = None;
    let mut last_activity = Instant::now();
    loop {
        line.clear();
        if !read_line(
            inner,
            &mut reader,
            &mut line,
            &writer,
            &active,
            &mut last_activity,
        ) {
            break;
        }
        if line.last() != Some(&b'\n') {
            if line.len() > LINE_MAX {
                let _ = emit(&writer, &error_value(0, "request_too_large", ""));
            }
            break;
        }
        line.pop();
        if inner.stop.load(Ordering::Acquire) {
            break;
        }
        // A client can read the whole reply and send its next request before
        // the previous OS thread exits. Once that worker has finished computing
        // its answer, join it to keep replies ordered without returning busy.
        if active
            .as_ref()
            .is_some_and(|a| a.thread.is_finished() || active_slot.lock().unwrap().is_none())
        {
            let _ = active.take().unwrap().thread.join();
            *active_slot.lock().unwrap() = None;
        }
        let request = match parse_request(&line) {
            Ok(request) => request,
            Err((id, code, message)) => {
                if emit(&writer, &error_value(id, code, &message)).is_err() {
                    break;
                }
                continue;
            }
        };
        if request.id <= last_id {
            if emit(&writer, &error_value(request.id, "nonincreasing_id", "")).is_err() {
                break;
            }
            continue;
        }
        last_id = request.id;
        let Some(engine) = inner.engine.upgrade().filter(|e| !e.stopping()) else {
            let _ = emit(&writer, &error_value(request.id, "engine_stopped", ""));
            break;
        };
        let started = inner.started_ms;
        let immediate = match request.method.as_str() {
            "cancel" => {
                let cancelled = match (&active, request.cancel_id) {
                    (Some(a), Some(target)) if a.id == target => {
                        let slot = active_slot.lock().unwrap();
                        if let Some(token) = slot.as_ref() {
                            token.store(1, Ordering::Release);
                            true
                        } else {
                            false
                        }
                    }
                    (_, None) => {
                        let _ = emit(
                            &writer,
                            &error_value(request.id, "invalid_request", "cancel needs cancel_id"),
                        );
                        continue;
                    }
                    _ => false,
                };
                let mut body = Map::new();
                body.insert("cancelled".into(), json!(cancelled));
                Some(reply(request.id, body))
            }
            "hello" => Some(hello(
                &engine,
                request.id,
                started,
                &inner.limits,
                inner.preview_text,
            )),
            "preview_text" if !inner.preview_text => Some(error_value(
                request.id,
                "disabled",
                "raw file previews are off; the owner enables them with FinditLiveIndexPreviews",
            )),
            "status" => Some(status(&engine, request.id, started)),
            "search" | "snippets" | "preview_text" => None,
            _ => Some(error_value(
                request.id,
                "unsupported_request",
                "see hello.methods",
            )),
        };
        if let Some(value) = immediate {
            if emit(&writer, &with_ignored(value, &request.ignored)).is_err() {
                break;
            }
            continue;
        }
        if active.is_some() {
            if emit(
                &writer,
                &error_value(request.id, "busy", "one request at a time per connection"),
            )
            .is_err()
            {
                break;
            }
            continue;
        }
        let token = Arc::new(AtomicU64::new(0));
        *active_slot.lock().unwrap() = Some(Arc::clone(&token));
        let worker_token = Arc::clone(&token);
        let worker_slot = Arc::clone(active_slot);
        let worker_writer = Arc::clone(&writer);
        let id = request.id;
        let thread = std::thread::Builder::new()
            .name("findit-live-query".into())
            .spawn(move || {
                let value = match request.method.as_str() {
                    "search" => run_search(&engine, &request, &worker_token, started),
                    "snippets" => run_snippets(&engine, &request, started),
                    _ => run_preview(&engine, &request, started),
                };
                // Claim the completed reply under the same lock as cancel.
                // Acknowledged cancellation must produce a cancelled result.
                let cancelled = {
                    let mut slot = worker_slot.lock().unwrap();
                    let cancelled = worker_token.load(Ordering::Acquire) != 0;
                    *slot = None;
                    cancelled
                };
                let value = if cancelled {
                    error_value(id, "cancelled", "")
                } else {
                    with_ignored(value, &request.ignored)
                };
                let _ = emit(&worker_writer, &value);
            });
        match thread {
            Ok(thread) => active = Some(Active { id, token, thread }),
            Err(_) => {
                *active_slot.lock().unwrap() = None;
                let _ = emit(&writer, &error_value(id, "busy", "no worker thread"));
            }
        }
    }
    // EOF, error or shutdown: cancel in-flight work so it cannot outlive the client.
    if let Some(a) = active {
        a.token.store(1, Ordering::Release);
        let _ = a.thread.join();
    }
    *active_slot.lock().unwrap() = None;
    let _ = writer.lock().unwrap().shutdown(std::net::Shutdown::Both);
}
