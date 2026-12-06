//! M2-047: download origin metadata recorded by macOS and the downloading app.
//!
//! Two extended attributes are read, never written or inferred:
//! - `com.apple.metadata:kMDItemWhereFroms`: a binary (or XML) property list
//!   holding an array of URL strings. Browsers usually store the download URL
//!   and the page it came from, but the order and meaning are set by the app
//!   that wrote it; Findit reports every entry and assigns no roles.
//! - `com.apple.quarantine`: `flags;hex-seconds;agent;event-uuid`. It says that
//!   an agent (Safari, Chrome, AirDrop…) quarantined the file, not where from.
//!
//! A host is only ever taken from a URL that is actually present. Nothing is
//! derived from file names, folders or the quarantine agent.

pub const WHERE_FROMS: &str = "com.apple.metadata:kMDItemWhereFroms";
pub const QUARANTINE: &str = "com.apple.quarantine";
/// The xattr payloads read per file are bounded.
pub const MAX_XATTR_BYTES: usize = 16 * 1024;
pub const MAX_URLS: usize = 16;
pub const MAX_URL_BYTES: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Quarantine {
    pub flags: u32,
    /// Seconds since 1970 written by the agent; `None` when unparseable.
    pub timestamp_s: Option<i64>,
    pub agent: String,
    pub event_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    /// No `kMDItemWhereFroms` attribute.
    Missing,
    /// The attribute exists but is not a readable list of strings.
    Unreadable,
    /// One or more recorded entries; `hosts` are their distinct lowercase hosts.
    Recorded {
        urls: Vec<String>,
        hosts: Vec<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Provenance {
    pub origin: Origin,
    pub quarantine: Option<Quarantine>,
}

impl Provenance {
    pub fn hosts(&self) -> &[String] {
        match &self.origin {
            Origin::Recorded { hosts, .. } => hosts,
            _ => &[],
        }
    }

    /// More than one distinct host was recorded: Findit cannot say which one
    /// is "the" source (download URL vs. referring page vs. redirect).
    pub fn is_ambiguous(&self) -> bool {
        self.hosts().len() > 1
    }

    /// `from:example.com` matches a recorded host equal to the value or a
    /// subdomain of it. Every recorded host is eligible; none is preferred.
    pub fn from_matches(&self, folded_domain: &[u8]) -> bool {
        self.hosts()
            .iter()
            .any(|host| domain_matches(host.as_bytes(), folded_domain))
    }

    pub fn status(&self) -> &'static str {
        match &self.origin {
            Origin::Missing => "missing",
            Origin::Unreadable => "unreadable",
            Origin::Recorded { hosts, .. } if hosts.is_empty() => "no-host",
            Origin::Recorded { hosts, .. } if hosts.len() > 1 => "ambiguous",
            Origin::Recorded { .. } => "recorded",
        }
    }
}

pub fn domain_matches(host: &[u8], domain: &[u8]) -> bool {
    !domain.is_empty()
        && (host == domain
            || (host.len() > domain.len()
                && host.ends_with(domain)
                && host[host.len() - domain.len() - 1] == b'.'))
}

/// Parses `com.apple.quarantine`. Malformed values yield `None`.
pub fn parse_quarantine(bytes: &[u8]) -> Option<Quarantine> {
    let text = std::str::from_utf8(bytes).ok()?;
    let text = text.trim_end_matches(['\0', '\n']);
    let mut parts = text.splitn(4, ';');
    let flags = u32::from_str_radix(parts.next()?, 16).ok()?;
    let timestamp_s = parts
        .next()
        .and_then(|raw| i64::from_str_radix(raw, 16).ok());
    let agent = parts.next().unwrap_or("").chars().take(256).collect();
    let event_id = parts
        .next()
        .unwrap_or("")
        .chars()
        .filter(|c| c.is_ascii_hexdigit() || *c == '-')
        .take(64)
        .collect();
    Some(Quarantine {
        flags,
        timestamp_s,
        agent,
        event_id,
    })
}

/// The lowercase host of an absolute URL, or `None` (data:, file:, relative,
/// malformed). No DNS or public-suffix knowledge is applied.
pub fn url_host(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    if scheme.is_empty()
        || !scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
        || scheme.eq_ignore_ascii_case("file")
    {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next()?;
    let host_port = authority.rsplit('@').next()?;
    let host = if let Some(stripped) = host_port.strip_prefix('[') {
        stripped.split(']').next()?
    } else {
        host_port.split(':').next()?
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    (!host.is_empty()
        && host.len() <= 253
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b':' | b'_')))
    .then_some(host)
}

/// Parses a `kMDItemWhereFroms` payload: `bplist00` array of strings, an XML
/// plist array, or a single string.
pub fn parse_where_froms(bytes: &[u8]) -> Origin {
    let mut raw_urls = Vec::new();
    let ok = if crate::plist::is_bplist(bytes) {
        crate::plist::bplist_strings(bytes, 4096, MAX_URLS * 4, MAX_URL_BYTES, true, |raw| {
            let s = match std::str::from_utf8(raw) {
                Ok(text) => text.to_owned(),
                Err(_) => raw.iter().map(|&b| b as char).collect(),
            };
            raw_urls.push(s);
        })
        .is_some()
    } else if crate::plist::is_xml_plist(bytes) {
        crate::plist::xml_strings(bytes, MAX_URLS + 1, true, |s| {
            raw_urls.push(s.to_owned());
        })
        .is_some()
    } else {
        false
    };
    if !ok {
        return Origin::Unreadable;
    }
    let urls: Vec<String> = raw_urls
        .into_iter()
        .map(|u| u.trim().to_string())
        .filter(|u| !u.is_empty() && u.len() <= MAX_URL_BYTES)
        .take(MAX_URLS)
        .collect();
    if urls.is_empty() {
        return Origin::Unreadable;
    }
    let mut hosts: Vec<String> = Vec::new();
    for url in &urls {
        if let Some(host) = url_host(url)
            && !hosts.contains(&host)
        {
            hosts.push(host);
        }
    }
    Origin::Recorded { urls, hosts }
}

/// Why an attribute could not be returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fetch {
    /// The file has no such attribute (`ENOATTR`).
    Absent,
    /// The file or attribute could not be read (permission, vanished, …).
    /// Constructed only by the Darwin attribute reader.
    #[allow(dead_code)]
    Failed,
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
fn get(path: &[u8], name: &str) -> Result<Vec<u8>, Fetch> {
    use std::ffi::{CString, c_void};
    const XATTR_NOFOLLOW: libc::c_int = 0x0001;
    if path.is_empty() {
        return Err(Fetch::Failed);
    }
    let c_name = CString::new(name).map_err(|_| Fetch::Failed)?;
    let mut buf = vec![0u8; MAX_XATTR_BYTES];
    let n = if path.len() < crate::longpath::DIRECT_MAX {
        let c_path = CString::new(path).map_err(|_| Fetch::Failed)?;
        // SAFETY: valid NUL-terminated strings and a writable buffer of `buf.len()`.
        unsafe {
            libc::getxattr(
                c_path.as_ptr(),
                c_name.as_ptr(),
                buf.as_mut_ptr() as *mut c_void,
                buf.len(),
                0,
                XATTR_NOFOLLOW,
            )
        }
    } else {
        // rfrust L2: a path at or over PATH_MAX is read through a descriptor
        // opened relative to its parent (never following a final symlink).
        let file = crate::longpath::open_leaf_nofollow(path).map_err(|_| Fetch::Failed)?;
        use std::os::fd::AsRawFd;
        // SAFETY: `file` keeps its descriptor open for the call; valid name
        // string and a writable buffer of `buf.len()`.
        unsafe {
            libc::fgetxattr(
                file.as_raw_fd(),
                c_name.as_ptr(),
                buf.as_mut_ptr() as *mut c_void,
                buf.len(),
                0,
                0,
            )
        }
    };
    if n < 0 {
        return Err(
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOATTR) {
                Fetch::Absent
            } else {
                Fetch::Failed
            },
        );
    }
    buf.truncate(n as usize);
    Ok(buf)
}

#[cfg(not(any(target_os = "macos", target_os = "ios")))]
fn get(_path: &[u8], _name: &str) -> Result<Vec<u8>, Fetch> {
    Err(Fetch::Absent)
}

/// Reads both attributes of `path` without following a final symlink. An
/// attribute that exists but cannot be read, or a file whose attributes
/// cannot be read at all, is `Unreadable` (status `unreadable`), never
/// `Missing`; both have no host, so `origin:unknown` matches either.
pub fn read(path: &[u8]) -> Provenance {
    let origin = match get(path, WHERE_FROMS) {
        Err(Fetch::Absent) => Origin::Missing,
        Err(Fetch::Failed) => Origin::Unreadable,
        Ok(bytes) => parse_where_froms(&bytes),
    };
    let quarantine = get(path, QUARANTINE)
        .ok()
        .and_then(|bytes| parse_quarantine(&bytes));
    Provenance { origin, quarantine }
}

/// A binary plist array of ASCII strings, as Safari and Chrome write it.
/// Used by tests and the parity harness to set fixtures.
pub fn encode_where_froms(urls: &[&str]) -> Vec<u8> {
    let mut out = b"bplist00".to_vec();
    let mut offsets = Vec::new();
    // Object 0: array of refs 1..=n (one-byte refs, n < 15).
    offsets.push(out.len());
    out.push(0xA0 | urls.len().min(14) as u8);
    for i in 0..urls.len().min(14) {
        out.push((i + 1) as u8);
    }
    for url in urls.iter().take(14) {
        offsets.push(out.len());
        let bytes = url.as_bytes();
        if bytes.len() < 15 {
            out.push(0x50 | bytes.len() as u8);
        } else {
            out.push(0x5F);
            out.push(0x11);
            out.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
        }
        out.extend_from_slice(bytes);
    }
    let table = out.len();
    for off in &offsets {
        out.extend_from_slice(&(*off as u16).to_be_bytes());
    }
    let mut trailer = [0u8; 32];
    trailer[6] = 2;
    trailer[7] = 1;
    trailer[8..16].copy_from_slice(&(offsets.len() as u64).to_be_bytes());
    trailer[24..32].copy_from_slice(&(table as u64).to_be_bytes());
    out.extend_from_slice(&trailer);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn where_froms_binary_round_trip_and_hosts() {
        let bytes = encode_where_froms(&[
            "https://cdn.Example.com/files/report.pdf?sig=1",
            "https://www.example.com/reports",
        ]);
        let Origin::Recorded { urls, hosts } = parse_where_froms(&bytes) else {
            panic!("expected recorded origin");
        };
        assert_eq!(urls.len(), 2);
        assert_eq!(hosts, vec!["cdn.example.com", "www.example.com"]);
        let p = Provenance {
            origin: parse_where_froms(&bytes),
            quarantine: None,
        };
        assert!(p.is_ambiguous());
        assert!(p.from_matches(b"example.com"));
        assert!(p.from_matches(b"cdn.example.com"));
        assert!(!p.from_matches(b"ample.com"));
        assert!(!p.from_matches(b"example.org"));
    }

    #[test]
    fn same_host_twice_is_not_ambiguous_and_odd_urls_have_no_host() {
        let bytes = encode_where_froms(&["https://a.test/x", "https://A.test/y"]);
        let p = Provenance {
            origin: parse_where_froms(&bytes),
            quarantine: None,
        };
        assert_eq!(p.status(), "recorded");
        assert_eq!(url_host("file:///Users/a/x.pdf"), None);
        assert_eq!(url_host("data:text/plain,hi"), None);
        assert_eq!(url_host("not a url"), None);
        assert_eq!(
            url_host("https://user:pw@host.test:8443/p"),
            Some("host.test".into())
        );
        let only_mail = encode_where_froms(&["message:%3Cabc@mail%3E"]);
        let p = Provenance {
            origin: parse_where_froms(&only_mail),
            quarantine: None,
        };
        assert_eq!(p.status(), "no-host");
    }

    #[test]
    fn malformed_payloads_are_unreadable_not_guessed() {
        assert_eq!(parse_where_froms(b"garbage"), Origin::Unreadable);
        assert_eq!(parse_where_froms(b"bplist00\x00\x01"), Origin::Unreadable);
        let mut bytes = encode_where_froms(&["https://a.test/x"]);
        let n = bytes.len();
        bytes[n - 9] = 0xFF; // table offset past the end
        assert_eq!(parse_where_froms(&bytes), Origin::Unreadable);
        let xml = b"<?xml version=\"1.0\"?><plist><array><string>https://x.test/a&amp;b</string></array></plist>";
        let Origin::Recorded { urls, .. } = parse_where_froms(xml) else {
            panic!()
        };
        assert_eq!(urls, vec!["https://x.test/a&b"]);
    }

    #[test]
    fn quarantine_fields() {
        let q =
            parse_quarantine(b"0083;65a1b2c3;Safari;F0A1B2C3-0000-4000-8000-0123456789AB").unwrap();
        assert_eq!(q.flags, 0x83);
        assert_eq!(q.timestamp_s, Some(0x65a1b2c3));
        assert_eq!(q.agent, "Safari");
        assert_eq!(q.event_id, "F0A1B2C3-0000-4000-8000-0123456789AB");
        let short = parse_quarantine(b"0081;zz;;").unwrap();
        assert_eq!(short.timestamp_s, None);
        assert_eq!(short.agent, "");
        assert!(parse_quarantine(b"not;hex").is_none());
    }
}
