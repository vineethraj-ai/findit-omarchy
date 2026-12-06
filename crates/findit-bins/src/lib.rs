#![forbid(unsafe_code)]

pub mod live_client;
pub mod pick;

use findit_engine::engine::{Engine, EngineError, Options};
use findit_engine::search::SearchResult;
use findit_engine::status::{Err as EngineErr, IndexState};
use std::io::{self, Write};
use std::ops::Deref;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::sync::{Arc, Weak};

pub struct RunningEngine(pub Arc<Engine>);
impl RunningEngine {
    pub fn create(options: Options) -> Result<Self, EngineError> {
        Engine::create(options).map(Self)
    }
}
/// M2-104: makes SIGINT/SIGTERM/SIGHUP stop an index writer cleanly. Call it
/// before the engine (and its threads) start, then publish the engine into the
/// returned slot with `Arc::downgrade`: the slot must not keep the engine alive,
/// or its stores would never close. On a signal the writer waits for any
/// snapshot write to finish (it is either committed whole or not at all), keeps
/// further writes from starting, removes its own temporaries and exits with
/// `128 + signal`.
pub fn stop_cleanly_on_termination() -> io::Result<Arc<std::sync::OnceLock<Weak<Engine>>>> {
    let slot: Arc<std::sync::OnceLock<Weak<Engine>>> = Arc::default();
    let waiting = Arc::clone(&slot);
    findit_sys::signals::on_termination(move |signal| {
        // A signal during start-up waits until the engine exists (start-up
        // stages its own writes through temporaries too); a failing start-up
        // exits on its own. An engine already dropped writes nothing more.
        let engine = loop {
            if let Some(engine) = waiting.get() {
                break engine.upgrade();
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        if let Some(engine) = engine {
            let _held = engine.hold_snapshot_writes();
            if let Some(dir) = engine.snapshot_dir() {
                let _ = findit_core::snapshot::remove_own_tmps(&dir);
                let _ = findit_core::snapshot::remove_own_tmps(
                    &dir.join(findit_sys::volumes::DIR_NAME),
                );
            }
            report_stop(signal);
            // Exit while still holding the snapshot-write guard.
            std::process::exit(128 + signal);
        }
        report_stop(signal);
    })?;
    Ok(slot)
}

fn report_stop(signal: i32) {
    let _ = writeln!(
        io::stderr(),
        "findit: stopped by signal {signal}; the saved index is the previous or the new complete snapshot"
    );
    let _ = io::stderr().flush();
}

impl Deref for RunningEngine {
    type Target = Engine;
    fn deref(&self) -> &Engine {
        &self.0
    }
}
impl Drop for RunningEngine {
    fn drop(&mut self) {
        self.0.destroy();
    }
}

pub fn args() -> Vec<Vec<u8>> {
    std::env::args_os()
        .skip(1)
        .map(|arg| arg.into_vec())
        .collect()
}

pub fn verbose_logging() {
    findit_engine::log::set_sink(Some(Box::new(|level, message| {
        use findit_engine::log::Level;
        let name = match level {
            Level::Error => "err",
            Level::Warn => "warn",
            Level::Info => "info",
            Level::Debug => "debug",
        };
        let _ = writeln!(io::stderr().lock(), "[{name}] {message}");
    })));
}

pub fn state_name(state: IndexState) -> &'static str {
    match state {
        IndexState::Cold => "cold",
        IndexState::Loading => "loading",
        IndexState::Ready => "ready",
        IndexState::Walking => "walking",
        IndexState::Refreshing => "refreshing",
        IndexState::Error => "err",
    }
}

pub fn error_name(error: EngineErr) -> &'static str {
    match error {
        EngineErr::Ok => "ok",
        EngineErr::InvalidArg => "invalid_arg",
        EngineErr::Nomem => "nomem",
        EngineErr::Io => "io",
        EngineErr::NeedFda => "need_fda",
        EngineErr::Busy => "busy",
        EngineErr::Canceled => "canceled",
        EngineErr::NotFound => "not_found",
        EngineErr::Unsupported => "unsupported",
        EngineErr::CorruptSnapshot => "corrupt_snapshot",
    }
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| {
            duration.as_millis().min(u64::MAX as u128) as u64
        })
}

pub fn support_default() -> Option<Vec<u8>> {
    if let Some(value) = std::env::var_os("FINDIT_APP_SUPPORT")
        && !value.is_empty()
    {
        return Some(value.into_vec());
    }
    if let Some(value) = std::env::var_os("XDG_DATA_HOME")
        && value.as_bytes().first() == Some(&b'/')
    {
        return Some(
            std::path::Path::new(&value)
                .join("findit")
                .into_os_string()
                .into_vec(),
        );
    }
    let home = std::env::var_os("HOME")?;
    if home.is_empty() {
        return None;
    }
    Some(
        std::path::Path::new(&home)
            .join(".local/share/findit")
            .into_os_string()
            .into_vec(),
    )
}

/// Default live-index socket. `$XDG_RUNTIME_DIR/findit/live-index.sock` when that
/// directory is absolute and the path fits a Unix socket address; otherwise the
/// socket sits next to the index.
pub fn live_socket_default(app_support: &std::path::Path) -> std::path::PathBuf {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") {
        let bytes = dir.as_bytes();
        if bytes.first() == Some(&b'/') {
            let mut path = Vec::with_capacity(bytes.len() + 24);
            path.extend_from_slice(bytes);
            path.extend_from_slice(b"/findit/live-index.sock");
            if path.len() <= 103 {
                return std::path::PathBuf::from(std::ffi::OsString::from_vec(path));
            }
        }
    }
    app_support.join(live_client::SOCKET_NAME)
}

/// Zig 0.14.1 std.json's default encoder escapes controls, quote and backslash,
/// but passes bytes >= 0x20 through, including invalid UTF-8. Preserve that
/// native behavior; lossy String conversion would alter path bytes.
pub fn json_string(out: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    out.write_all(b"\"")?;
    let mut start = 0;
    for (i, &byte) in bytes.iter().enumerate() {
        let escape: &[u8] = match byte {
            b'"' => b"\\\"",
            b'\\' => b"\\\\",
            8 => b"\\b",
            12 => b"\\f",
            b'\n' => b"\\n",
            b'\r' => b"\\r",
            b'\t' => b"\\t",
            0..=31 => b"",
            _ => continue,
        };
        out.write_all(&bytes[start..i])?;
        if escape.is_empty() {
            write!(out, "\\u{byte:04x}")?;
        } else {
            out.write_all(escape)?;
        }
        start = i + 1;
    }
    out.write_all(&bytes[start..])?;
    out.write_all(b"\"")
}

pub fn hit_json(out: &mut impl Write, result: &SearchResult, index: usize) -> io::Result<()> {
    let hit = &result.items[index];
    out.write_all(b"{\"path\":")?;
    json_string(out, result.path(index))?;
    out.write_all(b",\"basename\":")?;
    json_string(out, result.basename(index))?;
    write!(
        out,
        ",\"score\":{},\"flags\":{},\"file_id\":{},\"kind\":{},\"file_flags\":{},\"size\":{},\"mtime_ns\":{},\"match_mask\":{},\"repo_id\":{},\"spans\":[",
        hit.score,
        hit.flags,
        hit.file_id,
        hit.kind,
        hit.file_flags,
        hit.size,
        hit.mtime_ns,
        hit.match_mask,
        hit.repo_id
    )?;
    for (i, span) in result.spans_of(index).iter().take(64).enumerate() {
        if i != 0 {
            out.write_all(b",")?;
        }
        write!(
            out,
            "{{\"atom\":{},\"field\":{},\"start\":{},\"len\":{}}}",
            span.atom, span.field, span.start, span.len
        )?;
    }
    out.write_all(b"]}\n")
}

pub fn score_paths(out: &mut impl Write, result: &SearchResult) -> io::Result<()> {
    for (i, hit) in result.items.iter().enumerate() {
        write!(out, "{}\t", hit.score)?;
        out.write_all(result.path(i))?;
        out.write_all(b"\n")?;
    }
    Ok(())
}

pub fn trim<'a>(mut bytes: &'a [u8], chars: &[u8]) -> &'a [u8] {
    while bytes.first().is_some_and(|byte| chars.contains(byte)) {
        bytes = &bytes[1..];
    }
    while bytes.last().is_some_and(|byte| chars.contains(byte)) {
        bytes = &bytes[..bytes.len() - 1];
    }
    bytes
}

/// Zig's readUntilDelimiterOrEof has a fixed buffer and errors on overflow.
pub fn read_line(reader: &mut impl io::BufRead, max: usize, out: &mut Vec<u8>) -> io::Result<bool> {
    out.clear();
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(!out.is_empty());
        }
        let newline = available.iter().position(|&byte| byte == b'\n');
        let n = newline.unwrap_or(available.len());
        if out.len() + n >= max {
            return Err(io::Error::other(findit_sys::helper::LineTooLong));
        }
        out.extend_from_slice(&available[..n]);
        reader.consume(n + usize::from(newline.is_some()));
        if newline.is_some() {
            return Ok(true);
        }
    }
}
