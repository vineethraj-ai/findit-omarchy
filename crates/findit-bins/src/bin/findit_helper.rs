#![forbid(unsafe_code)]
use findit_bins::{RunningEngine, args, read_line, trim, verbose_logging};
use findit_core::snapshot::VerifyError;
use findit_engine::{
    content_indexer::{self, RemapError},
    engine::{EngineError, Options},
};
#[cfg(target_os = "macos")]
use findit_sys::helper::Bridge;
use findit_sys::helper::io_error_name;
use serde::Deserialize;
use std::fs::File;
use std::io::{self, BufReader, Read, Write};
use std::os::unix::ffi::OsStringExt;
use std::sync::Mutex;

const VERSION: &str = "1.0.0";
const TEXT_MAX: usize = 8 << 20;
const USAGE: &str = "usage: findit-helper --app-support DIR [options]\n\n  --app-support DIR   index location (required; must match the app's)\n  --content           index file bodies into content.sqlite (default on)\n  --no-content        do not index bodies\n  --semantic          also build semantic.sqlite vectors (needs an embedder)\n  --on-battery        defer bulk scans and neural embeddings until AC power\n  --content-max N     per-body cap in bytes (0 = engine default)\n  --policy-stdin      read policy JSON and ephemeral bookmarks before READY\n  -v, --verbose       engine log on stderr\n  -h, --help, --version\n\nSpeaks the line protocol described in the source header on stdin/stdout.\nNot intended to be run by hand; the findit app supervises it.\n";
static OUTPUT: Mutex<Option<File>> = Mutex::new(None);
struct OutputGuard;
impl Drop for OutputGuard {
    fn drop(&mut self) {
        content_indexer::set_pdf_emitter(None);
        *OUTPUT.lock().unwrap() = None;
    }
}
fn output(bytes: &[u8]) -> io::Result<()> {
    OUTPUT
        .lock()
        .unwrap()
        .as_mut()
        .ok_or_else(|| io::Error::other("missing helper output"))?
        .write_all(bytes)
}
fn emit_pdf(bytes: &[u8]) {
    let _ = output(bytes);
}
fn reply(bytes: &[u8]) -> io::Result<()> {
    if bytes.len() > 512 {
        output(b"ERROR reply\n")
    } else {
        output(bytes)
    }
}
fn die(code: i32, message: impl AsRef<[u8]>) -> ! {
    let _ = io::stderr().write_all(message.as_ref());
    let _ = io::stderr().write_all(b"\n");
    std::process::exit(code)
}
fn cat(parts: &[&[u8]]) -> Vec<u8> {
    parts.concat()
}
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Policy {
    roots: Vec<String>,
    bookmarks: Vec<String>,
    exclude_names: Vec<String>,
    exclude_paths: Vec<String>,
    include_exts: Vec<String>,
    exclude_exts: Vec<String>,
    index_hidden_files: bool,
    ignore_file: Option<String>,
    content_roots: Option<Vec<String>>,
    content_exclude: Vec<String>,
}
fn byte_strings(strings: Vec<String>) -> Vec<Vec<u8>> {
    strings.into_iter().map(String::into_bytes).collect()
}
fn integer<T: std::str::FromStr>(bytes: &[u8]) -> Option<T> {
    std::str::from_utf8(bytes).ok()?.parse().ok()
}
fn skip_fields(rest: &[u8]) -> Option<(i64, u64, &[u8])> {
    let s1 = rest.iter().position(|&b| b == b' ')?;
    let after = &rest[s1 + 1..];
    let s2 = after.iter().position(|&b| b == b' ')?;
    let mtime = integer(&rest[..s1])?;
    let size = integer(&after[..s2])?;
    let path = trim(&after[s2 + 1..], b" \t");
    if path.is_empty() {
        None
    } else {
        Some((mtime, size, path))
    }
}
fn discard(input: &mut impl Read, mut left: usize) -> io::Result<()> {
    let mut buffer = [0; 8192];
    while left > 0 {
        let n = left.min(buffer.len());
        input.read_exact(&mut buffer[..n])?;
        left -= n;
    }
    Ok(())
}
fn text(engine: &RunningEngine, input: &mut impl Read, rest: &[u8]) -> io::Result<()> {
    let Some(s1) = rest.iter().position(|&b| b == b' ') else {
        return output(b"ERROR text\n");
    };
    let after1 = &rest[s1 + 1..];
    let Some(s2) = after1.iter().position(|&b| b == b' ') else {
        return output(b"ERROR text\n");
    };
    let after2 = &after1[s2 + 1..];
    let Some(s3) = after2.iter().position(|&b| b == b' ') else {
        return output(b"ERROR text\n");
    };
    let (Some(mtime), Some(size), Some(length)) = (
        integer::<i64>(&rest[..s1]),
        integer::<u64>(&after1[..s2]),
        integer::<usize>(&after2[..s3]),
    ) else {
        return output(b"ERROR text\n");
    };
    let path = trim(&after2[s3 + 1..], b" \t");
    if path.is_empty() {
        discard(input, length)?;
        return output(b"ERROR text\n");
    }
    if length > TEXT_MAX {
        discard(input, length)?;
        return output(b"ERROR text too large\n");
    }
    let mut body = Vec::with_capacity(length);
    input.take(length as u64).read_to_end(&mut body)?;
    if body.len() != length {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    if let Some(content) = engine.shared.lock().unwrap().content.clone() {
        if trim(&body, b" \t\r\n").is_empty() {
            content.enqueue_skip(path, mtime, size);
        } else {
            content.enqueue_text(path, mtime, size, &body);
        }
    }
    output(b"OK text\n")
}
fn remap_name(error: &RemapError) -> &'static str {
    match error {
        RemapError::NoSnapshot => "NoSnapshot",
        RemapError::Snapshot(VerifyError::CorruptSnapshot | VerifyError::NewerVersion) => {
            "CorruptSnapshot"
        }
        RemapError::Snapshot(VerifyError::Io(error) | VerifyError::Seek(error)) => {
            io_error_name(error)
        }
    }
}
#[derive(Debug)]
enum Error {
    Io(io::Error),
    Policy(&'static str),
}
impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}
fn policy_error(error: &serde_json::Error) -> &'static str {
    if error.is_eof() {
        "UnexpectedEndOfInput"
    } else if error.is_syntax() {
        "SyntaxError"
    } else {
        let message = error.to_string();
        if message.starts_with("unknown field") {
            "UnknownField"
        } else if message.starts_with("duplicate field") {
            "DuplicateField"
        } else {
            "UnexpectedToken"
        }
    }
}
fn worker(arguments: Vec<Vec<u8>>) -> Result<i32, Error> {
    let (input, stdout) = findit_sys::helper::stdio()?;
    *OUTPUT.lock().unwrap() = Some(stdout);
    let _output = OutputGuard;
    let (
        mut support,
        mut index_content,
        mut semantic,
        mut on_battery,
        mut content_max,
        mut verbose,
        mut policy_stdin,
    ) = (None, true, false, false, 0u64, false, false);
    let mut i = 0;
    while i < arguments.len() {
        let arg = arguments[i].as_slice();
        match arg {
            b"--app-support" => {
                i += 1;
                support =
                    Some(arguments.get(i).map(Vec::as_slice).unwrap_or_else(|| {
                        die(2, b"findit-helper: --app-support needs a directory")
                    }));
            }
            b"--policy-stdin" => policy_stdin = true,
            b"--content" => index_content = true,
            b"--no-content" => index_content = false,
            b"--semantic" => semantic = true,
            b"--on-battery" => on_battery = true,
            b"--content-max" => {
                i += 1;
                let raw = arguments
                    .get(i)
                    .unwrap_or_else(|| die(2, b"findit-helper: --content-max needs a value"));
                content_max =
                    integer(raw).unwrap_or_else(|| die(2, b"findit-helper: bad --content-max"));
            }
            b"-v" | b"--verbose" => verbose = true,
            b"-h" | b"--help" => {
                output(USAGE.as_bytes())?;
                return Ok(0);
            }
            b"--version" => {
                output(format!("findit-helper {VERSION}\n").as_bytes())?;
                return Ok(0);
            }
            _ => die(
                2,
                cat(&[
                    b"findit-helper: unknown option '",
                    arg,
                    b"'\n",
                    USAGE.as_bytes(),
                ]),
            ),
        }
        i += 1;
    }
    let support = support
        .map(<[u8]>::to_vec)
        .or_else(|| std::env::var_os("FINDIT_APP_SUPPORT").map(OsStringExt::into_vec))
        .unwrap_or_else(|| {
            die(
                2,
                cat(&[
                    b"findit-helper: --app-support is required\n",
                    USAGE.as_bytes(),
                ]),
            )
        });
    if verbose {
        verbose_logging();
    }
    let mut input = BufReader::new(input);
    let mut policy_line = Vec::new();
    let policy: Policy = if policy_stdin {
        if !read_line(&mut input, 1024 * 1024, &mut policy_line)? {
            die(2, b"findit-helper: missing policy");
        }
        serde_json::from_slice(&policy_line).map_err(|error| Error::Policy(policy_error(&error)))?
    } else {
        Policy::default()
    };
    #[cfg(target_os = "macos")]
    {
        let bridge = if semantic || !policy.bookmarks.is_empty() {
            Bridge::near_executable().ok()
        } else {
            None
        };
        let _access = if !policy.bookmarks.is_empty() {
            let bridge = bridge.as_ref().unwrap_or_else(|| {
                die(1, b"findit-helper: folder-access bridge unavailable")
            });
            Some(bridge.acquire(&policy.bookmarks).unwrap_or_else(|error| {
                die(1, cat(&[b"findit-helper: ", error.to_string().as_bytes()]))
            }))
        } else {
            None
        };
        if semantic && let Some(model) = bridge.as_ref().and_then(|bridge| bridge.model(&support))
        {
            findit_store::semantic::set_embedder(Some(findit_store::semantic::Embedder {
                call: model.embed,
                dim: model.dimension,
                model_id: 0,
            }));
        }
    }
    #[cfg(not(target_os = "macos"))]
    if !policy.bookmarks.is_empty() {
        die(1, b"findit-helper: folder-access bridge unavailable");
    }
    content_indexer::set_pdf_emitter(Some(emit_pdf));
    content_indexer::set_initial_on_battery(on_battery);
    content_indexer::set_body_scope(
        policy.content_roots.map(byte_strings),
        byte_strings(policy.content_exclude),
    );
    let engine = match RunningEngine::create(Options {
        roots: byte_strings(policy.roots),
        app_support_dir: Some(support.clone()),
        exclude_names: byte_strings(policy.exclude_names),
        exclude_paths: byte_strings(policy.exclude_paths),
        include_exts: byte_strings(policy.include_exts),
        exclude_exts: byte_strings(policy.exclude_exts),
        index_hidden_files: policy.index_hidden_files,
        ignore_file: policy.ignore_file.map(String::into_bytes),
        read_only: true,
        persist: true,
        content_writer: true,
        index_content,
        index_semantic: semantic,
        content_max_bytes: content_max,
        ..Options::new(Vec::new())
    }) {
        Ok(engine) => engine,
        Err(EngineError::NoSnapshot | EngineError::CorruptSnapshot) => {
            io::stderr().write_all(&cat(&[b"findit-helper: no index at ", &support, b" yet\n"]))?;
            return Ok(3);
        }
        Err(error) => die(
            1,
            format!("findit-helper: cannot open the index: {error:?}"),
        ),
    };
    content_indexer::set_initial_on_battery(false);
    output(b"READY\n")?;
    let mut line = Vec::with_capacity(64 * 1024);
    loop {
        match read_line(&mut input, 64 * 1024, &mut line) {
            Ok(true) => {}
            Ok(false) => break,
            Err(error) => {
                let _ = writeln!(
                    io::stderr(),
                    "findit-helper: stdin: {}",
                    io_error_name(&error)
                );
                break;
            }
        }
        let command = trim(&line, b" \t\r");
        if command.is_empty() {
            continue;
        }
        match command {
            b"PING" => output(b"PONG\n")?,
            b"SCAN" | b"SCAN FORCE" => {
                let forced = command == b"SCAN FORCE";
                // A store found damaged since the last scan is replaced first.
                engine.rebuild_content_if_damaged();
                if let Some(content) = engine.shared.lock().unwrap().content.clone() {
                    if forced {
                        content.request_forced_scan();
                    } else {
                        content.request_scan();
                    }
                    output(b"OK scan requested\n")?;
                } else {
                    output(b"ERROR content indexing is off\n")?;
                }
            }
            b"POWER battery" | b"POWER ac" => {
                let battery = command == b"POWER battery";
                if let Some(content) = engine.shared.lock().unwrap().content.clone() {
                    content.set_on_battery(battery);
                }
                output(b"OK power\n")?;
            }
            b"REMAP" => match content_indexer::remap_snapshot(&engine) {
                Ok(()) => output(b"OK remap\n")?,
                Err(error) => reply(format!("ERROR remap {}\n", remap_name(&error)).as_bytes())?,
            },
            b"STATUS" => {
                let status = engine.status();
                let shared = engine.shared.lock().unwrap();
                let vectors = shared
                    .semantic
                    .as_ref()
                    .map_or(0, |store| store.vector_count());
                let revision = shared
                    .content
                    .as_ref()
                    .map_or(0, |content| content.revision());
                reply(
                    format!(
                        "STATUS files={} pending={} vectors={vectors} revision={revision}\n",
                        status.content_files, status.content_pending
                    )
                    .as_bytes(),
                )?;
            }
            b"QUIT" => {
                output(b"BYE\n")?;
                break;
            }
            _ if command.starts_with(b"CHANGED ") => {
                let path = trim(&command[8..], b" \t");
                if path.is_empty() {
                    output(b"ERROR changed needs a path\n")?;
                } else if let Some(content) = engine.shared.lock().unwrap().content.clone() {
                    content.enqueue_path(path);
                    output(b"OK changed\n")?;
                } else {
                    output(b"ERROR content indexing is off\n")?;
                }
            }
            _ if command.starts_with(b"REMOVED ") => {
                let path = trim(&command[8..], b" \t");
                if path.is_empty() {
                    output(b"ERROR removed needs a path\n")?;
                } else if let Some(content) = engine.shared.lock().unwrap().content.clone() {
                    content.on_removed(path);
                    output(b"OK removed\n")?;
                } else {
                    output(b"ERROR content indexing is off\n")?;
                }
            }
            _ if command.starts_with(b"PDFSKIP ") => {
                if let Some((mtime, size, path)) = skip_fields(&command[8..]) {
                    if let Some(content) = engine.shared.lock().unwrap().content.clone() {
                        content.enqueue_skip(path, mtime, size);
                    }
                    output(b"OK pdfskip\n")?;
                } else {
                    output(b"ERROR pdfskip\n")?;
                }
            }
            _ if command.starts_with(b"TEXT ") => {
                if let Err(error) = text(&engine, &mut input, &command[5..]) {
                    let _ = writeln!(
                        io::stderr(),
                        "findit-helper: text: {}",
                        io_error_name(&error)
                    );
                    break;
                }
            }
            _ => output(b"ERROR unknown command\n")?,
        }
    }
    Ok(0)
}
fn run_worker(arguments: Vec<Vec<u8>>) -> i32 {
    match worker(arguments) {
        Ok(code) => code,
        Err(error) => {
            let name = match &error {
                Error::Io(error) => io_error_name(error),
                Error::Policy(name) => name,
            };
            let _ = writeln!(io::stderr(), "error: {name}");
            1
        }
    }
}
fn main() {
    #[cfg(target_os = "macos")]
    if std::env::current_exe()
        .ok()
        .and_then(|path| {
            path.parent().map(|p| {
                p.as_os_str()
                    .as_bytes()
                    .ends_with(b"/app.findit.helper.xpc/Contents/MacOS")
            })
        })
        .unwrap_or(false)
    {
        if let Err(error) = findit_sys::helper::serve_xpc(run_worker) {
            let _ = writeln!(io::stderr(), "error: {error}");
            std::process::exit(1);
        }
        return;
    }
    let code = run_worker(args());
    if code != 0 {
        std::process::exit(code);
    }
}
