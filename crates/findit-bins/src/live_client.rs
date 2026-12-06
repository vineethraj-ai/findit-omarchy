//! M2-090 client for the live shared-index socket (`findit_engine::live_service`).
use serde_json::{Map, Value, json};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

pub use findit_engine::live_service::{PROTOCOL_MAJOR, PROTOCOL_MINOR, SOCKET_NAME};

/// Why the live index could not be used; shown in the fallback notice.
#[derive(Debug)]
pub enum Unavailable {
    NoServer,
    Stale,
    Denied,
    Protocol(String),
    Io(io::Error),
}

impl std::fmt::Display for Unavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Unavailable::NoServer => f.write_str("no live index server"),
            Unavailable::Stale => f.write_str("stale socket; the live index is not running"),
            Unavailable::Denied => f.write_str("permission denied"),
            Unavailable::Protocol(why) => write!(f, "incompatible live index: {why}"),
            Unavailable::Io(error) => write!(f, "{error}"),
        }
    }
}

pub struct LiveClient {
    writer: UnixStream,
    reader: BufReader<UnixStream>,
    next_id: u64,
    pub hello: Value,
}

impl LiveClient {
    /// Connects and negotiates the protocol (`hello`). A server that refuses
    /// our major, or answers with a different major, is `Protocol`.
    pub fn connect(path: &Path, timeout: Duration) -> Result<Self, Unavailable> {
        let stream = UnixStream::connect(path).map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => Unavailable::NoServer,
            io::ErrorKind::ConnectionRefused => Unavailable::Stale,
            io::ErrorKind::PermissionDenied => Unavailable::Denied,
            _ => Unavailable::Io(e),
        })?;
        stream
            .set_read_timeout(Some(timeout))
            .and_then(|()| stream.set_write_timeout(Some(timeout)))
            .map_err(Unavailable::Io)?;
        let writer = stream.try_clone().map_err(Unavailable::Io)?;
        let mut client = Self {
            writer,
            reader: BufReader::new(stream),
            next_id: 0,
            hello: Value::Null,
        };
        let hello = client
            .request("hello", Map::new())
            .map_err(Unavailable::Io)?;
        if let Some(error) = hello.get("error").and_then(Value::as_str) {
            return Err(if error == "permission_denied" {
                Unavailable::Denied
            } else {
                Unavailable::Protocol(error.to_string())
            });
        }
        let major = hello
            .pointer("/protocol/major")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if major != PROTOCOL_MAJOR {
            return Err(Unavailable::Protocol(format!("server protocol {major}")));
        }
        client.hello = hello;
        Ok(client)
    }

    /// Sends one request; returns the reply with the same id (which may carry
    /// an `error`). Other lines (none are expected) are skipped.
    pub fn request(&mut self, method: &str, mut fields: Map<String, Value>) -> io::Result<Value> {
        self.next_id += 1;
        let id = self.next_id;
        fields.insert("version".into(), json!(PROTOCOL_MAJOR));
        fields.insert("minor".into(), json!(PROTOCOL_MINOR));
        fields.insert("id".into(), json!(id));
        fields.insert("method".into(), json!(method));
        fields.insert("client".into(), json!("findit"));
        let mut line = serde_json::to_vec(&Value::Object(fields)).map_err(io::Error::other)?;
        line.push(b'\n');
        self.writer.write_all(&line)?;
        let mut buf = Vec::new();
        loop {
            buf.clear();
            let n = io::Read::take(&mut self.reader, 8 << 20).read_until(b'\n', &mut buf)?;
            if n == 0 || buf.last() != Some(&b'\n') {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "live index closed the connection",
                ));
            }
            let value: Value = serde_json::from_slice(&buf).map_err(io::Error::other)?;
            if value.get("id").and_then(Value::as_u64) == Some(id) {
                return Ok(value);
            }
            // id 0 is a connection-level refusal (busy, permission_denied).
            if value.get("id").and_then(Value::as_u64) == Some(0) && value.get("error").is_some() {
                return Ok(value);
            }
        }
    }
}

/// `YYYY-MM-DDTHH:MM:SSZ` for a Unix time in seconds (UTC, proleptic Gregorian).
pub fn iso_utc(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// rfrust L4: the stderr notice for a live answer served while the app is
/// still walking (its first full index, or a reconcile): the hits are real
/// but may be incomplete. Pending live events on a ready index are routine
/// and get no notice. `freshness` is the reply's `freshness` object.
pub fn scanning_notice(freshness: &Value) -> Option<String> {
    let scanning = freshness.get("scanning").and_then(Value::as_bool) == Some(true);
    let state = freshness.get("state").and_then(Value::as_str).unwrap_or("");
    (scanning && state != "ready").then(|| {
        format!(
            "findit: notice: the index is still scanning (state {state}, {} entries so far); results may be incomplete",
            freshness.get("files").and_then(Value::as_u64).unwrap_or(0)
        )
    })
}

/// The saved snapshot's modification time, for the stale-snapshot notice.
pub fn snapshot_time(app_support: &Path) -> Option<(i64, String)> {
    let modified = std::fs::metadata(app_support.join("index/snapshot.fndt"))
        .and_then(|m| m.modified())
        .ok()?;
    let secs = modified
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs() as i64;
    Some((secs, iso_utc(secs)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scanning_notice_only_while_the_app_walks() {
        let walking = serde_json::json!({"scanning": true, "state": "walking", "files": 12});
        let notice = scanning_notice(&walking).unwrap();
        assert!(notice.contains("results may be incomplete"), "{notice}");
        assert!(notice.contains("12 entries"));
        assert!(
            scanning_notice(&serde_json::json!({"scanning": true, "state": "refreshing"}))
                .is_some()
        );
        assert!(
            scanning_notice(&serde_json::json!({"scanning": true, "state": "ready"})).is_none()
        );
        assert!(
            scanning_notice(&serde_json::json!({"scanning": false, "state": "walking"})).is_none()
        );
        assert!(scanning_notice(&serde_json::Value::Null).is_none());
    }

    #[test]
    fn iso_utc_known_values() {
        assert_eq!(iso_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso_utc(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(iso_utc(1_794_787_199), "2026-11-15T23:59:59Z");
    }

    #[test]
    fn missing_socket_is_no_server_and_stale_socket_is_stale() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.sock");
        assert!(matches!(
            LiveClient::connect(&path, Duration::from_secs(1)),
            Err(Unavailable::NoServer)
        ));
        drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
        assert!(matches!(
            LiveClient::connect(&path, Duration::from_secs(1)),
            Err(Unavailable::Stale)
        ));
    }
}
