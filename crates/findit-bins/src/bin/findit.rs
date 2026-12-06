#![forbid(unsafe_code)]

use findit_bins::{
    RunningEngine, args, error_name, hit_json, json_string, live_client, live_socket_default,
    state_name, support_default, verbose_logging,
};
use findit_core::{
    query::{self, Query},
    url,
};
use findit_engine::{
    engine::{EngineError, Options},
    search::SearchResult,
    status::IndexState,
};
use findit_sys::helper::io_error_name;
use findit_sys::terminal::{Terminal, TerminalError};
use std::ffi::OsStr;
use std::io::{self, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::Instant;

// The workspace version is the product version; bump it with each release.
const VERSION: &str = env!("CARGO_PKG_VERSION");
const USAGE: &str = "usage: findit-cli [options] <query…>\n       findit-cli pick [options] [query…]\n       findit-cli status\n       findit-cli snippets <path> <query>\n       findit-cli link search <query…>\n       findit-cli link open <path>\n       findit-cli link reveal <path>\n       findit-cli origin <path>...\n\n  -n, --limit N        at most N hits (default 50, max 1000)\n  --json               one JSON object per hit (NDJSON)\n  --format FORMAT      one JSON object (json, alfred, or raycast); implies -q\n  --snippet            with --format, add a snippet when the query has content:\n  -0, --print0         NUL-separated paths\n  --scope DIR          restrict to that subtree\n  --context DIR        realpath of DIR for in:. / repo:. (not watched; uses the snapshot)\n  --bookmark NAME=DIR  named scope for in:@NAME (repeatable; overrides settings)\n  --app-support DIR    index location (default $FINDIT_APP_SUPPORT,\n                       $XDG_DATA_HOME/findit, or ~/.local/share/findit)\n  --live               require the live index (exit 3 if unavailable)\n  --snapshot           read the saved snapshot only (never the live index)\n  --live-socket PATH   live index socket (default\n                       $XDG_RUNTIME_DIR/findit/live-index.sock)\n  --index              not read-only: walk --root dirs (default $HOME) and\n                       write the snapshot (requires explicit --app-support)\n  --root DIR           root for --index (repeatable)\n  --url URL            handle a findit:// URL (search?q= / open?path= /\n                       reveal?path= / settings). Prints the action; does\n                       not launch the app. Local paths only.\n  --hidden             with --index: index hidden files\n  --content            with --index: also index text bodies (content.sqlite)\n  -q, --quiet          no stats line on stderr\n  -v, --verbose        engine log on stderr\n  -h, --help, --version\n\nexit: 0 hits/selection, 1 none/cancelled, 2 usage, 3 no index, 4 no tty\n";
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Search,
    Pick,
    Status,
    Snippets,
    Link,
    Origin,
}
#[derive(Clone, Copy)]
enum Format {
    Json,
    Alfred,
    Raycast,
}
fn die(code: i32, message: impl AsRef<[u8]>) -> ! {
    let mut out = io::stderr().lock();
    let _ = out.write_all(message.as_ref());
    let _ = out.write_all(b"\n");
    std::process::exit(code)
}
fn cat(parts: &[&[u8]]) -> Vec<u8> {
    parts.concat()
}
fn value<'a>(args: &'a [Vec<u8>], i: &mut usize, message: &[u8]) -> &'a [u8] {
    *i += 1;
    args.get(*i)
        .map(Vec::as_slice)
        .unwrap_or_else(|| die(2, message))
}
fn limit(raw: &[u8]) -> u32 {
    let n = std::str::from_utf8(raw)
        .ok()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or_else(|| die(2, cat(&[b"findit: bad -n value '", raw, b"'"])));
    if n == 0 || n > 1000 {
        die(2, b"findit: -n must be 1..1000");
    }
    n
}
fn format(raw: &[u8]) -> Format {
    match raw {
        b"json" => Format::Json,
        b"alfred" => Format::Alfred,
        b"raycast" => Format::Raycast,
        _ => die(2, b"findit: --format must be json, alfred, or raycast"),
    }
}
fn byte_path(raw: &[u8]) -> &Path {
    Path::new(OsStr::from_bytes(raw))
}
fn context_dir(raw: &[u8]) -> Vec<u8> {
    if raw.is_empty() {
        die(2, b"findit: --context needs a directory");
    }
    let path = std::fs::canonicalize(byte_path(raw))
        .unwrap_or_else(|_| die(2, cat(&[b"findit: --context not found: ", raw])));
    if !path.is_absolute() {
        die(2, b"findit: --context must be an absolute path");
    }
    if !path.is_dir() {
        die(
            2,
            cat(&[
                b"findit: --context is not a directory: ",
                path.as_os_str().as_bytes(),
            ]),
        );
    }
    path.into_os_string().into_vec()
}
fn settings(dir: &[u8], options: &mut Options, warn: bool) {
    let warning = |reason: &str| {
        if warn {
            let _ = writeln!(io::stderr(), "findit: settings.json ignored ({reason})");
        }
    };
    let file = match std::fs::File::open(byte_path(dir).join("settings.json")) {
        Ok(file) => file,
        Err(error) => {
            if error.kind() != io::ErrorKind::NotFound {
                warning(io_error_name(&error));
            }
            return;
        }
    };
    let mut bytes = Vec::new();
    if let Err(error) = file.take((2 << 20) + 1).read_to_end(&mut bytes) {
        warning(io_error_name(&error));
        return;
    }
    if bytes.len() > 2 << 20 {
        warning("StreamTooLong");
        return;
    }
    let parsed: serde_json::Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(error) => {
            warning(if error.is_eof() {
                "UnexpectedEndOfInput"
            } else {
                "SyntaxError"
            });
            return;
        }
    };
    let Some(object) = parsed.as_object() else {
        return;
    };
    let Some(scopes) = object.get("scopes") else {
        return;
    };
    let Some(scopes) = scopes.as_array() else {
        if warn {
            let _ =
                io::stderr().write_all(b"findit: settings.json scopes ignored (not an array)\n");
        }
        return;
    };
    for scope in scopes {
        let (Some(name), Some(path)) = (
            scope.get("name").and_then(|v| v.as_str()),
            scope.get("path").and_then(|v| v.as_str()),
        ) else {
            continue;
        };
        if name.is_empty()
            || path.is_empty()
            || options
                .bookmark_names
                .iter()
                .any(|old| old == name.as_bytes())
        {
            continue;
        }
        let mut path = path.as_bytes().to_vec();
        if (path == b"~" || path.starts_with(b"~/"))
            && let Some(home) = std::env::var_os("HOME")
        {
            let mut expanded = home.into_vec();
            if path.len() > 1 {
                expanded.push(b'/');
                expanded.extend_from_slice(&path[2..]);
            }
            path = expanded;
        }
        options.bookmark_names.push(name.as_bytes().to_vec());
        options.bookmark_paths.push(path);
    }
}
/// M2-047: recorded download origin, one JSON object per path. Every URL the
/// downloading app recorded is listed; no source is inferred or preferred.
fn emit_origin(words: &[&[u8]], out: &mut impl Write) -> io::Result<u8> {
    use findit_sys::provenance::{self, Origin};
    let mut code = 0;
    for &raw in words {
        // rfrust L2: realpath cannot resolve a path over PATH_MAX; an
        // absolute one is read as given (relative opens, never following).
        let path = match std::fs::canonicalize(byte_path(raw)) {
            Ok(path) => path.into_os_string().into_vec(),
            Err(_) if raw.starts_with(b"/") && raw.len() >= findit_sys::longpath::DIRECT_MAX => {
                raw.to_vec()
            }
            Err(_) => {
                let _ = io::stderr().write_all(&cat(&[b"findit: not found: ", raw, b"\n"]));
                code = 1;
                continue;
            }
        };
        let path = path.as_slice();
        let p = provenance::read(path);
        out.write_all(b"{\"path\":")?;
        json_string(out, path)?;
        write!(out, ",\"status\":\"{}\",\"urls\":[", p.status())?;
        if let Origin::Recorded { urls, .. } = &p.origin {
            for (i, url) in urls.iter().enumerate() {
                if i > 0 {
                    out.write_all(b",")?;
                }
                json_string(out, url.as_bytes())?;
            }
        }
        out.write_all(b"],\"hosts\":[")?;
        for (i, host) in p.hosts().iter().enumerate() {
            if i > 0 {
                out.write_all(b",")?;
            }
            json_string(out, host.as_bytes())?;
        }
        out.write_all(b"],\"quarantine\":")?;
        match &p.quarantine {
            None => out.write_all(b"null")?,
            Some(q) => {
                write!(out, "{{\"flags\":{},\"timestamp_s\":", q.flags)?;
                match q.timestamp_s {
                    Some(t) => write!(out, "{t}")?,
                    None => out.write_all(b"null")?,
                }
                out.write_all(b",\"agent\":")?;
                json_string(out, q.agent.as_bytes())?;
                out.write_all(b",\"event_id\":")?;
                json_string(out, q.event_id.as_bytes())?;
                out.write_all(b"}")?;
            }
        }
        out.write_all(b"}\n")?;
    }
    out.flush()?;
    Ok(code)
}
fn emit_link(words: &[&[u8]], out: &mut impl Write) -> io::Result<()> {
    let Some(&action) = words.first() else {
        die(2,b"findit: usage: findit link search <query> | findit link open <path> | findit link reveal <path>");
    };
    let (action, value) = match action {
        b"search" => {
            if words.len() < 2 {
                die(2, b"findit: link search needs a query");
            }
            (url::Action::Search, words[1..].join(&b' '))
        }
        b"open" | b"reveal" => {
            if words.len() != 2 {
                die(2, cat(&[b"findit: link ", action, b" needs one path"]));
            }
            (
                if action == b"open" {
                    url::Action::Open
                } else {
                    url::Action::Reveal
                },
                words[1].to_vec(),
            )
        }
        _ => die(2, b"findit: link action must be search, open, or reveal"),
    };
    let mut bytes = vec![0; value.len() * 3 + 32];
    let link = url::format_link(action, &value, &mut bytes)
        .unwrap_or_else(|error| die(2, format!("findit: cannot encode link ({error:?})")));
    out.write_all(link)?;
    out.write_all(b"\n")
}
fn has_content(query: &[u8]) -> bool {
    query.windows(8).enumerate().any(|(i, word)| {
        word == b"content:" && (i == 0 || matches!(query[i - 1], b' ' | b'\t' | b'\n' | b'!'))
    })
}
#[allow(clippy::too_many_arguments)] // Mirrors the native script-filter writer's inputs.
fn format_result(
    out: &mut impl Write,
    engine: &RunningEngine,
    result: &SearchResult,
    query: &[u8],
    shown: usize,
    warning: &[u8],
    format: Format,
    snippet: bool,
    notice: Option<&str>,
) -> io::Result<u8> {
    let code = u8::from(shown == 0);
    write!(
        out,
        "{{\"ok\":true,\"exit\":{code},\"gen\":{},\"filter_error\":{},\"warning\":",
        result.snapshot_gen, result.filter_error
    )?;
    if warning.is_empty() {
        out.write_all(b"null")?;
    } else {
        json_string(out, warning)?;
    }
    out.write_all(b",\"items\":[")?;
    for i in 0..shown {
        if i != 0 {
            out.write_all(b",")?;
        }
        let hit = &result.items[i];
        let path = result.path(i);
        out.write_all(b"{\"path\":")?;
        json_string(out, path)?;
        out.write_all(b",\"title\":")?;
        json_string(out, result.basename(i))?;
        out.write_all(b",\"subtitle\":")?;
        let parent = path
            .iter()
            .rposition(|&b| b == b'/')
            .map_or(&b""[..], |slash| &path[..slash.max(1)]);
        json_string(out, parent)?;
        write!(out, ",\"score\":{},\"kind\":", hit.score)?;
        json_string(
            out,
            match hit.kind {
                1 => b"file",
                2 => b"dir",
                3 => b"symlink",
                4 => b"package",
                _ => b"unknown",
            },
        )?;
        out.write_all(b",\"arg\":")?;
        json_string(out, path)?;
        if snippet && has_content(query) {
            out.write_all(b",\"snippet\":")?;
            match engine.content_snippets_json(hit.file_id, query) {
                Ok(json) => out.write_all(json.as_bytes())?,
                Err(_) => out.write_all(b"null")?,
            }
        }
        if matches!(format, Format::Alfred) {
            out.write_all(b",\"uid\":")?;
            json_string(out, path)?;
            out.write_all(b",\"icon\":{\"type\":\"fileicon\",\"path\":")?;
            json_string(out, path)?;
            out.write_all(b"}")?;
        }
        out.write_all(b"}")?;
    }
    out.write_all(b"],\"source\":\"snapshot\",\"stale_notice\":")?;
    match notice {
        Some(notice) => json_string(out, notice.as_bytes())?,
        None => out.write_all(b"null")?,
    }
    out.write_all(b"}\n")?;
    Ok(code)
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum LiveMode {
    Auto,
    Require,
    Never,
}
/// M2-104 bug 3: files of an unmounted volume (or a vanished root) are not
/// current. They are hidden from ordinary results and carry the offline file
/// flag (16) with `is:offline`; say so instead of leaving it implicit.
fn offline_notice(engine: &findit_engine::Engine, err: &mut impl Write) -> io::Result<()> {
    for (name, root, files) in findit_engine::volumes::offline_list(engine) {
        err.write_all(b"findit: notice: ")?;
        err.write_all(&name)?;
        err.write_all(b" (")?;
        err.write_all(&root)?;
        writeln!(
            err,
            ") is offline (not mounted); its {files} indexed entries are hidden unless the query has is:offline"
        )?;
    }
    Ok(())
}

const NO_CONTENT_INDEX: &[u8] =
    b"no content index (content indexing is off, or run findit-cli --index --content)";
const DAMAGED_CONTENT_INDEX: &[u8] = b"content index is damaged (index/content.sqlite); \
`findit-cli --index --content` rebuilds it";

const PARTIAL_CONTENT_INDEX: &[u8] = b"content index is incomplete (a content indexing run was \
interrupted or is still running); content: results may be missing until \
`findit-cli --index --content` finishes";

/// M2-104: a `content:` query over a partly built content store says so
/// (stderr notice; the script `warning` when there is no other).
fn partial_content_notice(
    query: &[u8],
    partial: bool,
    script: bool,
    warning: &mut Vec<u8>,
    err: &mut impl Write,
) -> io::Result<()> {
    if !partial || !has_content(query) {
        return Ok(());
    }
    if script {
        if warning.is_empty() {
            warning.extend_from_slice(PARTIAL_CONTENT_INDEX);
        }
        return Ok(());
    }
    err.write_all(b"findit: notice: ")?;
    err.write_all(PARTIAL_CONTENT_INDEX)?;
    err.write_all(b"\n")
}

/// The CLI's filter-error warning and whether nothing was searched.
fn filter_warning(
    query: &[u8],
    filter_error: u32,
    no_content: Option<&[u8]>,
    script: bool,
    err: &mut impl Write,
) -> io::Result<(Vec<u8>, bool)> {
    let mut warning = Vec::new();
    let mut dropped = false;
    if filter_error == 0 {
        return Ok((warning, dropped));
    }
    let term = query::error_term(query, filter_error);
    let reason = if let Some(why) = no_content.filter(|_| term.starts_with(b"content:")) {
        why
    } else {
        &b"bad value or unresolvable"[..]
    };
    warning = cat(&[b"filter '", term, b"' ignored: ", reason]);
    if !script {
        err.write_all(b"findit: warning: ")?;
        write!(err, "filter at byte {} ignored: ", filter_error - 1)?;
        err.write_all(reason)?;
        err.write_all(b"\n")?;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos().min(i64::MAX as u128) as i64);
    let mut parsed = Query::default();
    // Each dm: day boundary uses the offset in effect at that instant (L-11).
    parsed.parse_zoned(query, now, &mut findit_sys::local_gmtoff_s);
    if parsed.positive_terms_excluding(filter_error - 1) == 0 {
        dropped = true;
        if !script {
            err.write_all(b"findit: no other positive terms; nothing searched\n")?;
        } else {
            warning.extend_from_slice(b"; no other positive terms; nothing searched");
        }
    }
    Ok((warning, dropped))
}
fn stale_notice(dir: &[u8], reason: &str) -> String {
    let when = live_client::snapshot_time(byte_path(dir))
        .map_or_else(|| "an unknown time".to_string(), |(_, iso)| iso);
    format!("live index unavailable ({reason}); using stale snapshot from {when}")
}
fn value_str<'a>(value: &'a serde_json::Value, key: &str) -> &'a str {
    value
        .get(key)
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
}
fn value_u64(value: &serde_json::Value, key: &str) -> u64 {
    value
        .get(key)
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0)
}
/// `hit_json`'s key order and meaning for a live-service hit.
fn live_hit_json(out: &mut impl Write, hit: &serde_json::Value) -> io::Result<()> {
    out.write_all(b"{\"path\":")?;
    json_string(out, value_str(hit, "path").as_bytes())?;
    out.write_all(b",\"basename\":")?;
    json_string(out, value_str(hit, "name").as_bytes())?;
    write!(
        out,
        ",\"score\":{},\"flags\":{},\"file_id\":{},\"kind\":{},\"file_flags\":{},\"size\":{},\"mtime_ns\":{},\"match_mask\":{},\"repo_id\":{},\"spans\":",
        value_u64(hit, "score"),
        value_u64(hit, "hit_flags"),
        value_u64(hit, "file_id"),
        value_u64(hit, "kind"),
        value_u64(hit, "flags"),
        value_u64(hit, "size"),
        hit.get("mtime_ns")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(0),
        value_u64(hit, "match_mask"),
        value_u64(hit, "repo_id"),
    )?;
    let spans = hit
        .get("spans")
        .cloned()
        .unwrap_or_else(|| serde_json::json!([]));
    out.write_all(
        serde_json::to_string(&spans)
            .unwrap_or_else(|_| "[]".into())
            .as_bytes(),
    )?;
    out.write_all(b"}\n")
}
struct LiveSearch<'a> {
    query: &'a [u8],
    max: u32,
    scope: Option<&'a [u8]>,
    json: bool,
    print0: bool,
    quiet: bool,
    script: Option<Format>,
    snippet: bool,
}
/// M2-090 search through the live index. `Err` is a reason to fall
/// back to the snapshot (nothing has been written to stdout yet).
fn live_search(
    client: &mut live_client::LiveClient,
    s: &LiveSearch,
) -> Result<io::Result<u8>, String> {
    use serde_json::{Map, Value, json};
    let query = std::str::from_utf8(s.query).map_err(|_| "query is not UTF-8".to_string())?;
    let mut fields = Map::new();
    fields.insert("query".into(), json!(query));
    fields.insert("limit".into(), json!(s.max));
    fields.insert(
        "max_bytes".into(),
        json!(findit_engine::live_service::BUDGET_MAX),
    );
    if let Some(scope) = s.scope {
        let real =
            std::fs::canonicalize(byte_path(scope)).map_err(|_| "--scope not found".to_string())?;
        let real = real.to_str().ok_or("--scope is not UTF-8")?.to_string();
        fields.insert("roots".into(), json!([real]));
    }
    let reply = client
        .request("search", fields)
        .map_err(|e| e.to_string())?;
    if let Some(error) = reply.get("error").and_then(Value::as_str) {
        return Err(format!("live search failed: {error}"));
    }
    let hits = reply
        .get("hits")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let filter_error = value_u64(&reply, "filter_error") as u32;
    Ok((|| {
        let mut out = io::BufWriter::new(io::stdout().lock());
        let mut err = io::stderr();
        let no_content = (client.hello.get("content_index").and_then(Value::as_bool)
            == Some(false))
        .then_some(NO_CONTENT_INDEX);
        let (mut warning, dropped) = filter_warning(
            s.query,
            filter_error,
            no_content,
            s.script.is_some(),
            &mut err,
        )?;
        partial_content_notice(
            s.query,
            client.hello.get("content_coverage").and_then(Value::as_str) == Some("partial"),
            s.script.is_some(),
            &mut warning,
            &mut err,
        )?;
        let shown = if dropped {
            0
        } else {
            hits.len().min(s.max as usize)
        };
        let generation = value_u64(&reply, "snapshot_generation");
        if let Some(format) = s.script {
            let code = u8::from(shown == 0);
            write!(
                out,
                "{{\"ok\":true,\"exit\":{code},\"gen\":{generation},\"filter_error\":{filter_error},\"warning\":"
            )?;
            if warning.is_empty() {
                out.write_all(b"null")?;
            } else {
                json_string(&mut out, &warning)?;
            }
            out.write_all(b",\"items\":[")?;
            for (i, hit) in hits.iter().take(shown).enumerate() {
                if i != 0 {
                    out.write_all(b",")?;
                }
                let path = value_str(hit, "path").as_bytes();
                out.write_all(b"{\"path\":")?;
                json_string(&mut out, path)?;
                out.write_all(b",\"title\":")?;
                json_string(&mut out, value_str(hit, "name").as_bytes())?;
                out.write_all(b",\"subtitle\":")?;
                let parent = path
                    .iter()
                    .rposition(|&b| b == b'/')
                    .map_or(&b""[..], |slash| &path[..slash.max(1)]);
                json_string(&mut out, parent)?;
                write!(out, ",\"score\":{},\"kind\":", value_u64(hit, "score"))?;
                json_string(&mut out, value_str(hit, "kind_name").as_bytes())?;
                out.write_all(b",\"arg\":")?;
                json_string(&mut out, path)?;
                if s.snippet && has_content(s.query) {
                    out.write_all(b",\"snippet\":")?;
                    let mut fields = Map::new();
                    fields.insert("path".into(), json!(value_str(hit, "path")));
                    fields.insert("query".into(), json!(query));
                    match client.request("snippets", fields) {
                        Ok(reply) if reply.get("snippets").is_some() => out.write_all(
                            serde_json::to_string(&reply["snippets"])
                                .unwrap_or_else(|_| "null".into())
                                .as_bytes(),
                        )?,
                        _ => out.write_all(b"null")?,
                    }
                }
                if matches!(format, Format::Alfred) {
                    out.write_all(b",\"uid\":")?;
                    json_string(&mut out, path)?;
                    out.write_all(b",\"icon\":{\"type\":\"fileicon\",\"path\":")?;
                    json_string(&mut out, path)?;
                    out.write_all(b"}")?;
                }
                out.write_all(b"}")?;
            }
            out.write_all(b"],\"source\":\"live\",\"freshness\":")?;
            out.write_all(
                serde_json::to_string(&reply["freshness"])
                    .unwrap_or_else(|_| "null".into())
                    .as_bytes(),
            )?;
            out.write_all(b"}\n")?;
            out.flush()?;
            if let Some(notice) = live_client::scanning_notice(&reply["freshness"]) {
                writeln!(err, "{notice}")?;
            }
            return Ok(code);
        }
        let mut warned = false;
        for hit in hits.iter().take(shown) {
            if s.json {
                live_hit_json(&mut out, hit)?;
            } else {
                let path = value_str(hit, "path").as_bytes();
                if !s.print0 && !warned && path.iter().any(|b| matches!(b, b'\r' | b'\n')) {
                    err.write_all(b"findit: a path contains a newline; use -0 or --json for unambiguous output\n")?;
                    warned = true;
                }
                out.write_all(path)?;
                out.write_all(if s.print0 { b"\0" } else { b"\n" })?;
            }
        }
        out.flush()?;
        // rfrust L4: partial answers during the app's walk are flagged
        // (exit status unchanged), also with -q.
        if let Some(notice) = live_client::scanning_notice(&reply["freshness"]) {
            writeln!(err, "{notice}")?;
        }
        if value_u64(&reply, "omitted_non_utf8") != 0 {
            writeln!(
                err,
                "findit: {} non-UTF-8 path(s) omitted by the live index; use --snapshot to see them",
                value_u64(&reply, "omitted_non_utf8")
            )?;
        }
        if !s.quiet {
            let f = &reply["freshness"];
            writeln!(
                err,
                "# hits={shown} elapsed_ms={:.2} gen={generation} entries={} candidates={} scored={} atoms={} filter_error={filter_error} source=live state={} scanning={} last_fsevent_ms={}",
                value_u64(&reply, "elapsed_ns") as f64 / 1e6,
                value_u64(f, "files"),
                value_u64(&reply, "candidates"),
                value_u64(&reply, "scored"),
                value_u64(&reply, "atoms"),
                value_str(f, "state"),
                f.get("scanning").and_then(Value::as_bool).unwrap_or(false),
                value_u64(f, "last_fsevent_ms"),
            )?;
        }
        Ok(u8::from(shown == 0 || dropped))
    })())
}
fn live_status(client: &mut live_client::LiveClient, dir: &[u8]) -> Result<io::Result<u8>, String> {
    use serde_json::Value;
    let reply = client
        .request("status", serde_json::Map::new())
        .map_err(|e| e.to_string())?;
    if let Some(error) = reply.get("error").and_then(Value::as_str) {
        return Err(format!("live status failed: {error}"));
    }
    Ok((|| {
        let mut out = io::stdout().lock();
        write!(out, "{{\"source\":\"live\",\"state\":")?;
        json_string(&mut out, value_str(&reply, "state").as_bytes())?;
        write!(
            out,
            ",\"gen\":{},\"entries\":{},\"app_support\":",
            value_u64(&reply, "snapshot_generation"),
            value_u64(&reply, "files")
        )?;
        json_string(&mut out, dir)?;
        write!(
            out,
            ",\"read_only\":true,\"watching\":{},\"roots\":",
            reply
                .get("watching")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        )?;
        out.write_all(
            serde_json::to_string(&reply["roots"])
                .unwrap_or_else(|_| "[]".into())
                .as_bytes(),
        )?;
        out.write_all(b",\"scopes\":")?;
        out.write_all(
            serde_json::to_string(&reply["scopes"])
                .unwrap_or_else(|_| "[]".into())
                .as_bytes(),
        )?;
        // rfrust L4: the snapshot status keys, from the live engine (an
        // older server without them reports `unknown` / empty).
        out.write_all(b",\"content_index\":")?;
        json_string(
            &mut out,
            reply
                .get("content_index")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .as_bytes(),
        )?;
        for (key, empty) in [
            ("offline", "[]"),
            ("unreadable_dirs", "0"),
            ("unreadable_sample", "[]"),
        ] {
            write!(out, ",\"{key}\":")?;
            match reply.get(key) {
                Some(v) => out.write_all(v.to_string().as_bytes())?,
                None => out.write_all(empty.as_bytes())?,
            }
        }
        out.write_all(b",\"freshness\":")?;
        out.write_all(
            serde_json::to_string(&reply["freshness"])
                .unwrap_or_else(|_| "null".into())
                .as_bytes(),
        )?;
        out.write_all(b"}\n")?;
        Ok(0)
    })())
}
fn live_snippets(
    client: &mut live_client::LiveClient,
    raw_path: &[u8],
    query: &[u8],
) -> Result<io::Result<u8>, String> {
    use serde_json::{Map, Value, json};
    let path = std::fs::canonicalize(byte_path(raw_path))
        .unwrap_or_else(|_| die(1, cat(&[b"findit: not found: ", raw_path])));
    let path_str = path.to_str().ok_or("path is not UTF-8")?.to_string();
    let query = std::str::from_utf8(query).map_err(|_| "query is not UTF-8".to_string())?;
    let mut fields = Map::new();
    fields.insert("path".into(), json!(path_str));
    fields.insert("query".into(), json!(query));
    let reply = client
        .request("snippets", fields)
        .map_err(|e| e.to_string())?;
    match reply.get("error").and_then(Value::as_str) {
        None => {}
        Some("not_indexed" | "not_found") => {
            die(1, cat(&[b"findit: not indexed: ", path_str.as_bytes()]))
        }
        Some("sensitive") => die(1, b"findit: snippets: refused (secret-named file)"),
        Some(error) => return Err(format!("live snippets failed: {error}")),
    }
    Ok((|| {
        let mut out = io::stdout().lock();
        writeln!(
            out,
            "{}",
            serde_json::to_string(&reply["snippets"]).unwrap_or_else(|_| "[]".into())
        )?;
        Ok(0)
    })())
}
/// `--index` defaults when the caller left that list empty. Walker built-ins
/// still apply; these add the Linux names and home paths the walker does not.
fn default_index_excludes(options: &mut Options) {
    if options.exclude_names.is_empty() {
        options.exclude_names = [
            b".git".as_slice(),
            b"node_modules",
            b"target",
            b".cache",
            b"__pycache__",
            b".venv",
            b".snapshots",
            b".cargo",
            b".rustup",
        ]
        .into_iter()
        .map(<[u8]>::to_vec)
        .collect();
    }
    if options.exclude_paths.is_empty()
        && let Some(home) = std::env::var_os("HOME")
        && !home.is_empty()
    {
        let home = home.into_vec();
        for suffix in [
            b".local/share/Trash".as_slice(),
            b".local/share/Steam",
            b".local/share/flatpak",
        ] {
            let mut path = home.clone();
            if !path.ends_with(b"/") {
                path.push(b'/');
            }
            path.extend_from_slice(suffix);
            options.exclude_paths.push(path);
        }
    }
}
fn run() -> io::Result<u8> {
    let timer = Instant::now();
    let args = args();
    let mut mode = Mode::Search;
    let mut options = Options::new(Vec::new());
    let mut max = 50;
    let (mut json, mut print0, mut quiet, mut verbose, mut index, mut snippet) =
        (false, false, false, false, false, false);
    let (mut scope, mut context, mut app_support, mut url_arg) = (None, None, None, None);
    let mut live_mode = LiveMode::Auto;
    let mut live_socket: Option<&[u8]> = None;
    let mut script = None;
    let mut words = Vec::new();
    let (mut done, mut first) = (false, true);
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_slice();
        if !done && arg.len() > 1 && arg[0] == b'-' {
            match arg {
                b"--" => done = true,
                b"-n" | b"--limit" => {
                    let message = cat(&[b"findit: ", arg, b" needs a value"]);
                    max = limit(value(&args, &mut i, &message));
                }
                b"--json" => json = true,
                b"--format" => {
                    script = Some(format(value(
                        &args,
                        &mut i,
                        b"findit: --format needs json, alfred, or raycast",
                    )))
                }
                b"--snippet" => snippet = true,
                b"-0" | b"--print0" => print0 = true,
                b"--scope" => {
                    scope = Some(value(&args, &mut i, b"findit: --scope needs a directory"))
                }
                b"--context" => {
                    context = Some(value(&args, &mut i, b"findit: --context needs a directory"))
                }
                b"--bookmark" => {
                    let raw = value(&args, &mut i, b"findit: --bookmark needs NAME=DIR");
                    let eq = raw
                        .iter()
                        .position(|&b| b == b'=')
                        .unwrap_or_else(|| die(2, b"findit: --bookmark needs NAME=DIR"));
                    if eq == 0 || eq + 1 == raw.len() {
                        die(2, b"findit: --bookmark needs a nonempty name and directory");
                    }
                    options.bookmark_names.push(raw[..eq].to_vec());
                    options.bookmark_paths.push(raw[eq + 1..].to_vec());
                }
                b"--app-support" => {
                    app_support = Some(value(
                        &args,
                        &mut i,
                        b"findit: --app-support needs a directory",
                    ))
                }
                b"--index" => index = true,
                b"--live" => live_mode = LiveMode::Require,
                b"--snapshot" => live_mode = LiveMode::Never,
                b"--live-socket" => {
                    live_socket = Some(value(&args, &mut i, b"findit: --live-socket needs a path"))
                }
                b"--root" => options
                    .roots
                    .push(value(&args, &mut i, b"findit: --root needs a directory").to_vec()),
                b"--url" => {
                    url_arg = Some(value(&args, &mut i, b"findit: --url needs a findit:// URL"))
                }
                b"--hidden" => options.index_hidden_files = true,
                b"--content" => options.index_content = true,
                b"-q" | b"--quiet" => quiet = true,
                b"-v" | b"--verbose" => verbose = true,
                b"-h" | b"--help" => {
                    io::stdout().write_all(USAGE.as_bytes())?;
                    return Ok(0);
                }
                b"--version" => {
                    writeln!(io::stdout(), "findit-cli {VERSION}")?;
                    return Ok(0);
                }
                _ if arg.starts_with(b"-n") && arg.get(2).is_some_and(u8::is_ascii_digit) => {
                    max = limit(&arg[2..])
                }
                _ if arg.starts_with(b"--format=") => {
                    if arg.len() == 9 {
                        die(2, b"findit: --format needs json, alfred, or raycast");
                    }
                    script = Some(format(&arg[9..]));
                }
                _ => die(
                    2,
                    cat(&[b"findit: unknown option '", arg, b"'\n", USAGE.as_bytes()]),
                ),
            }
            i += 1;
            continue;
        }
        if first && !done {
            first = false;
            let selected = match arg {
                b"pick" => Some(Mode::Pick),
                b"status" => Some(Mode::Status),
                b"snippets" => Some(Mode::Snippets),
                b"link" => Some(Mode::Link),
                b"origin" => Some(Mode::Origin),
                _ => None,
            };
            if let Some(selected) = selected {
                mode = selected;
                i += 1;
                continue;
            }
        }
        first = false;
        words.push(arg);
        i += 1;
    }
    if mode == Mode::Link {
        emit_link(&words, &mut io::stdout().lock())?;
        return Ok(0);
    }
    if mode == Mode::Origin {
        if words.is_empty() {
            die(2, b"findit: origin needs <path>...");
        }
        return emit_origin(&words, &mut io::stdout().lock());
    }
    if script.is_some() && mode != Mode::Search {
        die(2, b"findit: --format applies to search only");
    }
    if script.is_some() && json {
        die(2, b"findit: --format and --json cannot be combined");
    }
    if script.is_some() && print0 {
        die(2, b"findit: --format and -0 cannot be combined");
    }
    if script.is_some() {
        quiet = true;
    }
    if mode == Mode::Snippets && words.len() < 2 {
        die(2, b"findit: snippets needs <path> <query>");
    }
    let mut query = if mode == Mode::Snippets || mode == Mode::Status {
        Vec::new()
    } else {
        words.join(&b' ')
    };
    if let Some(raw) = url_arg {
        let mut buffer = [0; query::RAW_CAP * 4];
        let route = url::parse(raw, &mut buffer).unwrap_or_else(|error| {
            die(
                2,
                format!("findit: bad --url ({error:?}, length {})", raw.len()).as_bytes(),
            )
        });
        match route.action {
            url::Action::Search => query = route.value.to_vec(),
            url::Action::Open | url::Action::Reveal => {
                let mut out = io::stdout().lock();
                out.write_all(if route.action == url::Action::Open {
                    b"open\t"
                } else {
                    b"reveal\t"
                })?;
                out.write_all(route.value)?;
                out.write_all(b"\n")?;
                return Ok(0);
            }
            url::Action::Settings => {
                io::stdout().write_all(b"settings\n")?;
                return Ok(0);
            }
        }
    }
    if verbose {
        verbose_logging();
    }
    let dir = app_support
        .map(<[u8]>::to_vec)
        .or_else(support_default)
        .unwrap_or_else(|| die(3, b"findit: $HOME is not set; pass --app-support"));
    let mut fallback: Option<String> = None;
    if !index
        && live_mode != LiveMode::Never
        && matches!(mode, Mode::Search | Mode::Status | Mode::Snippets)
    {
        let local_only = if context.is_some() || !options.bookmark_names.is_empty() {
            Some("--context/--bookmark need the snapshot engine".to_string())
        } else {
            None
        };
        let socket = live_socket.map_or_else(
            || live_socket_default(byte_path(&dir)),
            |p| byte_path(p).to_path_buf(),
        );
        let attempt = match local_only {
            Some(reason) => Err(reason),
            None => {
                match live_client::LiveClient::connect(&socket, std::time::Duration::from_secs(30))
                {
                    Err(reason) => Err(reason.to_string()),
                    Ok(mut client) => match mode {
                        Mode::Status => live_status(&mut client, &dir),
                        Mode::Snippets => {
                            live_snippets(&mut client, words[0], &words[1..].join(&b' '))
                        }
                        _ => live_search(
                            &mut client,
                            &LiveSearch {
                                query: &query,
                                max,
                                scope,
                                json,
                                print0,
                                quiet,
                                script,
                                snippet,
                            },
                        ),
                    },
                }
            }
        };
        match attempt {
            Ok(result) => return result,
            Err(reason) if live_mode == LiveMode::Require => {
                die(3, format!("findit: --live: {reason}"))
            }
            Err(reason) => fallback = Some(stale_notice(&dir, &reason)),
        }
    }
    if let Some(notice) = &fallback
        && script.is_none()
    {
        let _ = writeln!(io::stderr(), "findit: notice: {notice}");
    }
    settings(&dir, &mut options, !quiet);
    let context = context.map(context_dir);
    options.max_results = max;
    options.persist = true;
    options.app_support_dir = Some(dir.clone());
    if index {
        options.verify_content_pages = true;
        if app_support.is_none() {
            die(
                2,
                b"findit: --index requires an explicit --app-support directory",
            );
        }
        if options.roots.is_empty() {
            options.roots.push(
                std::env::var_os("HOME")
                    .map(OsStringExt::into_vec)
                    .unwrap_or_else(|| die(2, b"findit: --index needs --root (no $HOME)")),
            );
        }
        default_index_excludes(&mut options);
    } else {
        options.roots.clear();
        options.read_only = true;
        options.index_content = true;
    }
    // M2-104: a writer stops on SIGINT/SIGTERM/SIGHUP only between snapshot writes.
    let stop_slot = index.then(|| {
        findit_bins::stop_cleanly_on_termination()
            .unwrap_or_else(|err| die(3, format!("findit: cannot handle signals: {err}")))
    });
    let engine=RunningEngine::create(options).unwrap_or_else(|error|{
        if index {match error{EngineError::IndexInUse=>die(3,cat(&[b"findit: index at ",&dir,b" is already being written by another process"])),_=>die(3,format!("findit: cannot start the engine: {error:?}"))}}
        match error {
            EngineError::NoSnapshot=>die(3,cat(&[b"findit: no index at ",&dir,b"/index/snapshot.fndt\nRun `findit-cli --index --root <dir> --app-support <dir>` to build the index."])),
            EngineError::CorruptSnapshot=>die(3,cat(&[b"findit: the snapshot at ",&dir,format!("/index is corrupt or from an older index (format v{} required); run `findit-cli --index` to rebuild it.",findit_core::snapshot::VERSION).as_bytes()])),
            _=>die(3,cat(&[b"findit: cannot open the index at ",&dir,format!(": {error:?}").as_bytes()])),
        }
    });
    if let Some(slot) = &stop_slot {
        let _ = slot.set(std::sync::Arc::downgrade(&engine.0));
    }
    if index {
        engine.wait_idle();
        let deep = engine.dirs_depth_limited.load(Ordering::Acquire);
        if deep > 0 {
            let _ = writeln!(
                io::stderr(),
                "findit: notice: {deep} folder(s) are deeper than {} levels; their contents are not indexed",
                findit_engine::walk::MAX_DEPTH
            );
        }
        // M2-104 bug 4: folders the walk could not open are reported.
        let (n, sample) = engine.unreadable_dirs(5);
        if n > 0 {
            let mut err = io::stderr();
            let _ = write!(
                err,
                "findit: notice: {n} folder(s) could not be read (permission denied) and their contents are not indexed:"
            );
            for p in &sample {
                let _ = err.write_all(b" ");
                let _ = err.write_all(p);
            }
            let _ = writeln!(
                err,
                "{} (findit status lists them)",
                if n as usize > sample.len() {
                    " …"
                } else {
                    ""
                }
            );
        }
    }
    if engine.get_state() == IndexState::Error {
        die(3, cat(&[b"findit: ", engine.message_str().as_bytes()]));
    }
    if let Some(scope) = scope {
        findit_engine::search::set_scope(&engine, Some(scope));
    }
    if let Some(context) = context.as_deref() {
        engine.set_context(Some(context));
    }
    let open_ns = timer.elapsed().as_nanos();
    let mut out = io::BufWriter::new(io::stdout().lock());
    let mut err = io::stderr();
    match mode {
        Mode::Status => {
            let st = engine.status();
            write!(
                out,
                "{{\"state\":\"{}\",\"gen\":{},\"entries\":{},\"snapshot_bytes\":{},\"mmap_ms\":{},\"open_ms\":{},\"app_support\":",
                state_name(st.state),
                st.snapshot_gen,
                st.file_count,
                st.snapshot_bytes,
                st.launch_mmap_ns / 1_000_000,
                open_ns / 1_000_000
            )?;
            json_string(&mut out, &dir)?;
            write!(out, ",\"read_only\":{},\"roots\":[", !index)?;
            let config = engine.config.lock().unwrap();
            for (i, root) in config.roots.iter().enumerate() {
                if i != 0 {
                    out.write_all(b",")?;
                }
                json_string(&mut out, root)?;
            }
            drop(config);
            out.write_all(b"],\"message\":")?;
            let end = st
                .message
                .iter()
                .position(|&b| b == 0)
                .unwrap_or(st.message.len());
            json_string(&mut out, &st.message[..end])?;
            out.write_all(b",\"scopes\":[")?;
            let content = engine.content_index_state();
            let offline = findit_engine::volumes::offline_list(&engine);
            let (unreadable_n, unreadable) = engine.unreadable_dirs(20);
            let shared = engine.shared.lock().unwrap();
            for (i, name) in shared.extra.bookmark_names.iter().enumerate() {
                if i != 0 {
                    out.write_all(b",")?;
                }
                json_string(&mut out, name)?;
            }
            write!(out, "],\"content_index\":\"{content}\",\"offline\":[")?;
            for (i, (name, root, files)) in offline.iter().enumerate() {
                if i != 0 {
                    out.write_all(b",")?;
                }
                out.write_all(b"{\"name\":")?;
                json_string(&mut out, name)?;
                out.write_all(b",\"root\":")?;
                json_string(&mut out, root)?;
                write!(out, ",\"entries\":{files}}}")?;
            }
            out.write_all(b"]")?;
            write!(
                out,
                ",\"unreadable_dirs\":{unreadable_n},\"unreadable_sample\":["
            )?;
            for (i, p) in unreadable.iter().enumerate() {
                if i != 0 {
                    out.write_all(b",")?;
                }
                json_string(&mut out, p)?;
            }
            out.write_all(b"]")?;
            out.write_all(b",\"source\":\"snapshot\",\"stale_notice\":")?;
            match &fallback {
                Some(notice) => json_string(&mut out, notice.as_bytes())?,
                None => out.write_all(b"null")?,
            }
            out.write_all(b"}\n")?;
        }
        Mode::Snippets => {
            let path = std::fs::canonicalize(byte_path(words[0]))
                .unwrap_or_else(|_| die(1, cat(&[b"findit: not found: ", words[0]])));
            let path = path.as_os_str().as_bytes();
            let id = engine
                .shared
                .lock()
                .unwrap()
                .index
                .lookup_path(path)
                .unwrap_or_else(|| die(1, cat(&[b"findit: not indexed: ", path])));
            let query = words[1..].join(&b' ');
            let json = engine
                .content_snippets_json(id, &query)
                .unwrap_or_else(|error| die(1, format!("findit: snippets: {}", error_name(error))));
            writeln!(out, "{json}")?;
        }
        Mode::Pick => {
            let terminal = Terminal::open(true).unwrap_or_else(|error| match error {
                TerminalError::StderrNotTty => die(4, b"findit pick: stderr is not a terminal"),
                TerminalError::NoInputTty => die(
                    4,
                    b"findit pick: no terminal (stdin is not a tty and /dev/tty cannot be opened)",
                ),
                TerminalError::NotATerminal => die(4, b"findit pick: not a terminal"),
                TerminalError::Io(error) => die(4, format!("findit pick: {error}")),
            });
            let chosen = findit_bins::pick::run(&engine, &query, &terminal)?;
            drop(terminal);
            let Some(path) = chosen else {
                return Ok(1);
            };
            out.write_all(&path)?;
            out.write_all(if print0 { b"\0" } else { b"\n" })?;
        }
        Mode::Search => {
            let result = engine.query(&query);
            // M2-104 bug 2: a damaged content store is reported, not silent.
            let no_content = if engine.content_is_damaged() {
                Some(DAMAGED_CONTENT_INDEX)
            } else {
                engine
                    .shared
                    .lock()
                    .unwrap()
                    .content
                    .is_none()
                    .then_some(NO_CONTENT_INDEX)
            };
            let (mut warning, dropped) = filter_warning(
                &query,
                result.filter_error,
                no_content,
                script.is_some(),
                &mut err,
            )?;
            partial_content_notice(
                &query,
                no_content.is_none() && engine.content_is_partial(),
                script.is_some(),
                &mut warning,
                &mut err,
            )?;
            if script.is_none() {
                offline_notice(&engine, &mut err)?;
            }
            let shown = if dropped {
                0
            } else {
                result.items.len().min(max as usize)
            };
            if let Some(format) = script {
                let code = format_result(
                    &mut out,
                    &engine,
                    &result,
                    &query,
                    shown,
                    &warning,
                    format,
                    snippet,
                    fallback.as_deref(),
                )?;
                out.flush()?;
                return Ok(code);
            }
            let mut warned = false;
            for i in 0..shown {
                if json {
                    hit_json(&mut out, &result, i)?;
                } else {
                    let path = result.path(i);
                    if !print0 && !warned && path.iter().any(|b| matches!(b, b'\r' | b'\n')) {
                        err.write_all(b"findit: a path contains a newline; use -0 or --json for unambiguous output\n")?;
                        warned = true;
                    }
                    out.write_all(path)?;
                    out.write_all(if print0 { b"\0" } else { b"\n" })?;
                }
            }
            out.flush()?;
            if !quiet {
                writeln!(
                    err,
                    "# hits={shown} elapsed_ms={:.2} gen={} entries={} mmap_ms={} open_ms={} candidates={} scored={} atoms={} filter_error={}",
                    result.elapsed_ns as f64 / 1e6,
                    result.snapshot_gen,
                    engine.record_count.load(Ordering::Acquire),
                    engine.launch_mmap_ns.load(Ordering::Acquire) / 1_000_000,
                    open_ns / 1_000_000,
                    result.candidates,
                    result.scored,
                    result.atom_count,
                    result.filter_error
                )?;
            }
            if result.items.is_empty() || dropped {
                return Ok(1);
            }
        }
        Mode::Link | Mode::Origin => unreachable!(),
    }
    out.flush()?;
    Ok(0)
}
fn main() {
    match run() {
        Ok(0) => {}
        Ok(code) => std::process::exit(i32::from(code)),
        Err(error) => {
            let _ = writeln!(
                io::stderr(),
                "error: {}",
                findit_sys::helper::io_error_name(&error)
            );
            std::process::exit(1);
        }
    }
}
