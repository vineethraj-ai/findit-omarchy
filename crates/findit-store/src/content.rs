//! FTS5 trigram content store (`<app_support_dir>/index/content.sqlite`, `engine/src/content.zig`).

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use findit_core::ignore::strip_slash;
use findit_core::index::{Index, path_hash};
use findit_core::query::{FilterKind, Query};
use findit_core::score::path_basename;
use findit_core::text::fold;
use rusqlite::{Connection, OpenFlags, params};
use serde::{Deserialize, Serialize};

use crate::{SqlText, semantic};

pub const DB_NAME: &str = "content.sqlite";
pub const DB_VERSION: i64 = 1;
pub const SNIPPET_FOLD_MAX: usize = 16 << 10;
pub const DEFAULT_MAX_BYTES: u64 = 2 << 20;
pub const BATCH: usize = 64;
pub const BATCH_BYTES: usize = 4 << 20;
pub const SNIFF_BYTES: usize = 512;
pub const SCAN_CHUNK: u32 = 4096;
pub const MAX_SNIPPETS: usize = 20;
pub const SNIPPET_TEXT_MAX: usize = 240;
pub const FILTERS_ONLY_LIMIT: usize = 200;
pub const WITH_ATOMS_LIMIT: usize = 20_000;
pub const NEGATED_LIMIT: usize = 100_000;
pub const SCAN_ROWS_MAX: usize = 200_000;
pub const MAX_TEXT_EXT: usize = 16;
const DELTA_LOG_CAP: u64 = 1 << 20;

pub const TEXT_EXTS: &[&[u8]] = &[
    b"txt",
    b"md",
    b"rst",
    b"log",
    b"csv",
    b"json",
    b"yaml",
    b"yml",
    b"toml",
    b"xml",
    b"html",
    b"htm",
    b"swift",
    b"zig",
    b"c",
    b"h",
    b"m",
    b"mm",
    b"cpp",
    b"hpp",
    b"rs",
    b"go",
    b"py",
    b"js",
    b"ts",
    b"tsx",
    b"jsx",
    b"rb",
    b"java",
    b"kt",
    b"cs",
    b"sh",
    b"zsh",
    b"bash",
    b"sql",
    b"css",
    b"scss",
    b"plist",
    b"ini",
    b"cfg",
    b"conf",
    b"env",
    b"svelte",
    b"gradle",
    b"markdown",
];

pub fn is_text_ext(name: &[u8]) -> bool {
    let Some(dot) = name.iter().rposition(|&b| b == b'.') else {
        return false;
    };
    if dot == 0 {
        return false;
    }
    let ext = &name[dot + 1..];
    if ext.is_empty() || ext.len() > MAX_TEXT_EXT {
        return false;
    }
    TEXT_EXTS.iter().any(|&want| ext.eq_ignore_ascii_case(want))
}

pub fn is_pdf_name(name: &[u8]) -> bool {
    let base = path_basename(name);
    let Some(dot) = base.iter().rposition(|&b| b == b'.') else {
        return false;
    };
    if dot == 0 {
        return false;
    }
    base[dot + 1..].eq_ignore_ascii_case(b"pdf")
}

/// Formats extracted by the native host. Raw package bytes must never enter FTS.
pub fn is_extracted_name(name: &[u8]) -> bool {
    if is_pdf_name(name) {
        return true;
    }
    let base = path_basename(name);
    let Some(dot) = base.iter().rposition(|&b| b == b'.') else {
        return false;
    };
    dot > 0
        && [
            b"docx".as_slice(),
            b"odt",
            b"xlsx",
            b"pptx",
            b"ods",
            b"odp",
            b"epub",
            // M2-042: system importers (RTF, Word 97-2004, Safari web archive)
            // and the embedded iWork Quick Look preview. The host labels each
            // anchor with its origin; none of these is native iWork parsing.
            b"rtf",
            b"doc",
            b"webarchive",
            b"pages",
            b"numbers",
            b"key",
            // M2 fixapp: RFC 822 mail, host-extracted (headers + text/plain body).
            b"eml",
        ]
        .iter()
        .any(|ext| base[dot + 1..].eq_ignore_ascii_case(ext))
}

pub fn is_secret_name(name: &[u8]) -> bool {
    let base = path_basename(name);
    if base.is_empty() {
        return false;
    }
    const EXACT: &[&[u8]] = &[b"id_rsa", b"id_ed25519", b"id_ecdsa", b"credentials.json"];
    if EXACT.iter().any(|&want| base.eq_ignore_ascii_case(want)) {
        return true;
    }
    for suf in [b".pem".as_slice(), b".key", b".p12", b".env"] {
        if base.len() >= suf.len() && base[base.len() - suf.len()..].eq_ignore_ascii_case(suf) {
            return true;
        }
    }
    false
}

/// Blanks credentials in place with ASCII spaces. The buffer length never
/// changes and newlines inside a blanked span are kept, so line/column,
/// snippet and anchor byte offsets stay valid.
///
/// Recognised (I-1):
/// - PEM private key blocks: `[-----]BEGIN [<UPPER WORDS> ]PRIVATE KEY[ BLOCK][-----]`
///   (RSA, EC, DSA, OPENSSH, ENCRYPTED, PGP, …) through the matching `END`
///   label; without an `END` within 256 KiB, 8 KiB from `BEGIN` are blanked.
/// - Vendor tokens by prefix: Anthropic `sk-ant-`, OpenAI `sk-proj-` and
///   `sk-` + ≥20 token bytes, GitHub `ghp_ gho_ ghu_ ghs_ ghr_ github_pat_`,
///   Slack `xoxb- xoxp- xoxa- xoxr- xoxs- xapp-`, Stripe `sk_live_ rk_live_
///   sk_test_ rk_test_`, AWS key ids `AKIA`/`ASIA` + exactly 16 `[A-Z0-9]`,
///   Google `AIza` + ≥35 token bytes, and JWTs (`eyJ…` three base64url
///   segments of ≥10 bytes joined by `.`).
/// - `Bearer <token>`: only the token (≥8 bytes, with a digit or ≥20 bytes,
///   so prose like "the bearer of" survives); the word stays.
/// - Assignments `<key> [quote] (=|:) [quote]<value>` for the case-insensitive
///   keys in [`SECRET_KEYS`]: only the value (≤512 bytes) is blanked, so the
///   document stays findable by "password". Empty values are ignored.
///
/// Boundaries: a token prefix must start a word (previous byte not
/// `[A-Za-z0-9_-]`), so "risk-free" or "task_live_x" never match. A key may
/// end a compound identifier (`DB_PASSWORD`, `spring.datasource.password`)
/// but must be followed by a non-word byte (`password_hint` is not a key).
/// Token bytes are `[A-Za-z0-9_-]`; a token therefore ends at whitespace,
/// quotes, `<>`, `,`, `;`, `)`, `.` (JWT aside) or any other punctuation.
/// Unquoted values end at whitespace, quotes, `,;&<>)]}`; quoted values end
/// at their closing quote (backslash escapes honoured) or end of line.
pub fn redact_secrets(buf: &mut [u8]) {
    blank_private_keys(buf);
    let mut i = 0usize;
    while i < buf.len() {
        let b = buf[i];
        // Cheap prefilter: every prefix and key starts with one of these letters.
        if !matches!(
            b.to_ascii_lowercase(),
            b'a' | b'b' | b'c' | b'e' | b'g' | b'p' | b'r' | b's' | b'x'
        ) {
            i += 1;
            continue;
        }
        let prev = (i > 0).then(|| buf[i - 1]);
        let hit = if prev.is_none_or(|p| !is_token_byte(p)) {
            secret_token(buf, i)
        } else {
            None
        };
        let hit = hit.or_else(|| {
            prev.is_none_or(|p| !p.is_ascii_alphanumeric())
                .then(|| secret_assignment(buf, i))
                .flatten()
        });
        match hit {
            Some((start, end)) => {
                blank_span(&mut buf[start..end]);
                i = end.max(i + 1);
            }
            None => i += 1,
        }
    }
}

/// rfrust L1: bytes read past a cap and redacted together with the kept
/// prefix. A secret that starts before the cap and is cut by it (an AWS key id
/// needs exactly 16 bytes, an `sk-` token 20) is no longer recognised in the
/// cut prefix, so its first bytes leaked; redacting a window that extends this
/// far past the cap and truncating afterwards blanks it whole. It exceeds every
/// bounded look-ahead of [`redact_secrets`] (assignment values: 512 bytes, a
/// PEM block without an `END` label: 8 KiB).
pub const REDACT_LOOKAHEAD: usize = 16 * 1024;

/// The first `cap` bytes of `src`, redacted as if the whole of `src` (up to
/// [`REDACT_LOOKAHEAD`] past the cap) had been: append them to `out`.
pub fn extend_redacted_prefix(out: &mut Vec<u8>, src: &[u8], cap: usize) {
    let cap = cap.min(src.len());
    let at = out.len();
    out.extend_from_slice(&src[..(cap.saturating_add(REDACT_LOOKAHEAD)).min(src.len())]);
    redact_secrets(&mut out[at..]);
    out.truncate(at + cap);
}

/// Lower-case assignment keys whose value is a credential.
pub const SECRET_KEYS: &[&[u8]] = &[
    b"aws_secret_access_key",
    b"secret_access_key",
    b"client_secret",
    b"private_key",
    b"access_token",
    b"auth_token",
    b"secret_key",
    b"api_key",
    b"apikey",
    b"api-key",
    b"password",
    b"passwd",
    b"secret",
    b"pwd",
];

/// (prefix, minimum token bytes after it). Longer `sk-…` prefixes precede `sk-`.
const TOKEN_PREFIXES: &[(&[u8], usize)] = &[
    (b"sk-ant-", 1),
    (b"sk-proj-", 8),
    (b"sk-", 20),
    (b"sk_live_", 8),
    (b"sk_test_", 8),
    (b"rk_live_", 8),
    (b"rk_test_", 8),
    (b"ghp_", 1),
    (b"gho_", 1),
    (b"ghu_", 1),
    (b"ghs_", 1),
    (b"ghr_", 1),
    (b"github_pat_", 8),
    (b"xoxb-", 8),
    (b"xoxp-", 8),
    (b"xoxa-", 8),
    (b"xoxr-", 8),
    (b"xoxs-", 8),
    (b"xapp-", 8),
    (b"AIza", 35),
];

const VALUE_CAP: usize = 512;

#[inline]
fn is_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

/// End of the run of bytes satisfying `ok` starting at `from`.
#[inline]
fn run_end(buf: &[u8], from: usize, ok: impl Fn(u8) -> bool) -> usize {
    from + buf[from.min(buf.len())..]
        .iter()
        .take_while(|&&b| ok(b))
        .count()
}

/// Spaces over every byte except `\n`, so line numbers after a span hold.
#[inline]
fn blank_span(span: &mut [u8]) {
    for b in span {
        if *b != b'\n' {
            *b = b' ';
        }
    }
}

/// Moves `end` past UTF-8 continuation bytes so a blank never splits a scalar.
#[inline]
fn scalar_end(buf: &[u8], mut end: usize) -> usize {
    while end < buf.len() && (buf[end] & 0xC0) == 0x80 {
        end += 1;
    }
    end
}

/// A secret token starting at word boundary `i`: the byte range to blank.
fn secret_token(buf: &[u8], i: usize) -> Option<(usize, usize)> {
    let rest = &buf[i..];
    for &(prefix, min) in TOKEN_PREFIXES {
        if rest.starts_with(prefix) {
            let tail = i + prefix.len();
            let end = run_end(buf, tail, is_token_byte);
            if end - tail >= min {
                return Some((i, end));
            }
        }
    }
    if rest.starts_with(b"AKIA") || rest.starts_with(b"ASIA") {
        let end = run_end(buf, i + 4, |b| b.is_ascii_uppercase() || b.is_ascii_digit());
        if end - (i + 4) == 16 && buf.get(end).is_none_or(|&b| !is_token_byte(b)) {
            return Some((i, end));
        }
    }
    if rest.starts_with(b"eyJ") {
        let mut at = i;
        for seg in 0..3 {
            let end = run_end(buf, at, is_token_byte);
            if end - at < 10 {
                return None;
            }
            if seg == 2 {
                return Some((i, end));
            }
            if buf.get(end) != Some(&b'.') {
                return None;
            }
            at = end + 1;
        }
    }
    if rest.len() > 6 && rest[..6].eq_ignore_ascii_case(b"bearer") {
        let start = run_end(buf, i + 6, |b| b == b' ' || b == b'\t');
        if start == i + 6 {
            return None;
        }
        let mut end = run_end(buf, start, |b| {
            is_token_byte(b) || matches!(b, b'.' | b'~' | b'+' | b'/' | b'=')
        });
        while end > start && buf[end - 1] == b'.' {
            end -= 1;
        }
        let tok = &buf[start..end];
        if tok.len() >= 8 && (tok.len() >= 20 || tok.iter().any(u8::is_ascii_digit)) {
            return Some((start, end));
        }
    }
    None
}

/// `<key> [quote] (=|:|:=|=>) [quote]<value>`: the value range to blank.
fn secret_assignment(buf: &[u8], i: usize) -> Option<(usize, usize)> {
    let rest = &buf[i..];
    let key = SECRET_KEYS.iter().find(|key| {
        rest.len() > key.len()
            && rest[..key.len()].eq_ignore_ascii_case(key)
            && !is_token_byte(rest[key.len()])
    })?;
    let blank = |b: u8| b == b' ' || b == b'\t';
    let mut j = i + key.len();
    if matches!(buf[j], b'"' | b'\'') {
        j += 1;
    }
    j = run_end(buf, j, blank);
    if !matches!(buf.get(j), Some(b'=' | b':')) {
        return None;
    }
    j = run_end(buf, j + 1, |b| b == b'=' || b == b'>');
    j = run_end(buf, j, blank);
    let quote = buf
        .get(j)
        .copied()
        .filter(|q| matches!(q, b'"' | b'\'' | b'`'));
    if quote.is_some() {
        j += 1;
    }
    let start = j;
    let limit = (start + VALUE_CAP).min(buf.len());
    let mut end = start;
    match quote {
        Some(q) => {
            while end < limit && !matches!(buf[end], b'\n' | b'\r') && buf[end] != q {
                end += if buf[end] == b'\\' { 2 } else { 1 };
            }
            end = end.min(limit);
        }
        None => {
            while end < limit
                && !matches!(
                    buf[end],
                    b' ' | b'\t'
                        | b'\r'
                        | b'\n'
                        | b'"'
                        | b'\''
                        | b'`'
                        | b','
                        | b';'
                        | b'&'
                        | b'<'
                        | b'>'
                        | b')'
                        | b']'
                        | b'}'
                )
            {
                end += 1;
            }
        }
    }
    (end > start).then(|| (start, scalar_end(buf, end)))
}

/// After `BEGIN `/`END ` at `p`: `[<UPPER WORDS> ]PRIVATE KEY[ BLOCK][-----]`.
fn private_key_label_end(buf: &[u8], p: usize) -> Option<usize> {
    const MARK: &[u8] = b"PRIVATE KEY";
    let words = run_end(buf, p, |b| {
        b.is_ascii_uppercase() || b.is_ascii_digit() || b == b' '
    });
    let window = &buf[p..words.min(p + 24 + MARK.len())];
    let at = window.windows(MARK.len()).position(|w| w == MARK)?;
    let mut end = p + at + MARK.len();
    if buf[end..].starts_with(b" BLOCK") {
        end += 6;
    }
    Some(run_end(buf, end, |b| b == b'-').min(end + 5))
}

fn blank_private_keys(buf: &mut [u8]) {
    const BEGIN: &[u8] = b"BEGIN ";
    const END: &[u8] = b"END ";
    const FIND_END: usize = 256 << 10;
    const NO_END: usize = 8192;
    let mut from = 0usize;
    while from + BEGIN.len() <= buf.len() {
        let Some(rel) = buf[from..].windows(BEGIN.len()).position(|w| w == BEGIN) else {
            return;
        };
        let i = from + rel;
        let Some(after) = private_key_label_end(buf, i + BEGIN.len()) else {
            from = i + BEGIN.len();
            continue;
        };
        let start = i - buf[from..i]
            .iter()
            .rev()
            .take_while(|&&b| b == b'-')
            .take(5)
            .count();
        let window = &buf[after..(after + FIND_END).min(buf.len())];
        let mut stop = None;
        let mut at = 0usize;
        while let Some(rel) = window[at..].windows(END.len()).position(|w| w == END) {
            let e = after + at + rel;
            if let Some(label_end) = private_key_label_end(buf, e + END.len()) {
                stop = Some(label_end);
                break;
            }
            at += rel + END.len();
        }
        let stop = scalar_end(buf, stop.unwrap_or_else(|| (after + NO_END).min(buf.len())));
        blank_span(&mut buf[start..stop]);
        from = stop;
    }
}

#[inline]
pub fn is_extensionless(name: &[u8]) -> bool {
    !name.is_empty() && !name.contains(&b'.')
}

#[inline]
pub fn is_text_candidate(name: &[u8]) -> bool {
    is_text_ext(name) || is_extensionless(name)
}

#[inline]
pub fn looks_binary(head: &[u8]) -> bool {
    let n = head.len().min(SNIFF_BYTES);
    head[..n].contains(&0)
}

pub fn looks_utf8(head: &[u8]) -> bool {
    let mut n = head.len().min(SNIFF_BYTES);
    if head.len() >= SNIFF_BYTES {
        let mut i = n;
        for _ in 0..4 {
            if i == 0 {
                break;
            }
            i -= 1;
            let b = head[i];
            if (b & 0xC0) == 0x80 {
                continue;
            }
            let need = match b {
                0x00..=0x7f => 1,
                0xc0..=0xdf => 2,
                0xe0..=0xef => 3,
                0xf0..=0xf7 => 4,
                _ => return false,
            };
            if i + need > n {
                n = i;
            }
            break;
        }
    }
    std::str::from_utf8(&head[..n]).is_ok()
}

pub fn lossy_utf8(bytes: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_string();
    }
    let mut out = String::with_capacity(bytes.len() + 8);
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        let need = match b {
            0x00..=0x7f => 1,
            0xc0..=0xdf => 2,
            0xe0..=0xef => 3,
            0xf0..=0xf7 => 4,
            _ => {
                out.push('\u{FFFD}');
                i += 1;
                continue;
            }
        };
        if i + need <= bytes.len()
            && let Ok(s) = std::str::from_utf8(&bytes[i..i + need])
        {
            out.push_str(s);
            i += need;
        } else {
            out.push('\u{FFFD}');
            i += 1;
        }
    }
    out
}

#[inline]
pub fn meta_matches(mtime_ns: i64, size: u64, have_mtime: i64, have_size: u64) -> bool {
    mtime_ns == have_mtime && size == have_size
}

#[inline]
fn has_non_ascii(s: &[u8]) -> bool {
    s.iter().any(|&b| b >= 0x80)
}

pub fn fold_body(out: &mut Vec<u8>, start: usize) {
    let raw = &out[start..];
    if !has_non_ascii(raw) {
        return;
    }
    let mut tmp = vec![0u8; 4 * raw.len()];
    let f_len = fold::fold(&mut tmp, raw).len();
    out.truncate(start);
    out.extend_from_slice(&tmp[..f_len]);
}

pub fn build_expr(terms: &[&[u8]], op: &str) -> String {
    let mut out = String::new();
    for (i, &t) in terms.iter().enumerate() {
        if i > 0 {
            out.push_str(op);
        }
        out.push('"');
        for &b in t {
            if b == b'"' {
                out.push('"');
            }
            out.push(b as char);
        }
        out.push('"');
    }
    out
}

pub fn snippet_window(line: &[u8], col: usize) -> (usize, usize) {
    if line.len() <= SNIPPET_TEXT_MAX {
        return (0, line.len());
    }
    let half = SNIPPET_TEXT_MAX / 2;
    let mut start = col.saturating_sub(half);
    if start + SNIPPET_TEXT_MAX > line.len() {
        start = line.len() - SNIPPET_TEXT_MAX;
    }
    let mut end = start + SNIPPET_TEXT_MAX;
    while start < col && (line[start] & 0xC0) == 0x80 {
        start += 1;
    }
    while end > col + 1 && end < line.len() && (line[end] & 0xC0) == 0x80 {
        end -= 1;
    }
    (start, end)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Snippet {
    pub line: u32,
    pub col: u32,
    pub text: String,
    /// Logical location of a host-extracted document ("Paragraph 3",
    /// "Budget!B4", "Page 2"). Absent for plain text files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor: Option<String>,
    /// Original 1-based PDF/preview page, when the source has pages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<u32>,
    /// Non-body origin: `ocr`, `table`, `annotation`, `preview` or `import`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    /// OCR/detected-table/preview values are never confirmed data.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unverified: bool,
}

/// M2-044: host-extracted bodies may carry logical/page anchors. The helper
/// `TEXT` payload is then `ANCHORED_MAGIC`, one JSON header line, and the
/// segment texts joined by `\n`. Segment `n` values are UTF-8 byte lengths.
pub const ANCHORED_MAGIC: &[u8] = b"\x1eFINDIT-ANCHORED 1\n";
pub const ANCHOR_HEADER_MAX: usize = 4 << 20;
pub const MAX_ANCHOR_SEGMENTS: usize = 50_000;
pub const ANCHOR_LABEL_MAX: usize = 512;
pub const ANCHOR_KINDS: &[&str] = &["text", "ocr", "table", "annotation", "preview", "import"];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AnchorSegment {
    #[serde(rename = "l")]
    pub label: String,
    #[serde(rename = "p", default, skip_serializing_if = "Option::is_none")]
    pub page: Option<u32>,
    #[serde(rename = "k", default = "text_kind")]
    pub kind: String,
    #[serde(rename = "n")]
    pub len: usize,
}

fn text_kind() -> String {
    "text".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AnchorHeader {
    pub v: u32,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub coverage: String,
    pub segments: Vec<AnchorSegment>,
}

impl AnchorHeader {
    /// Unverified origins can never become confirmed data by being indexed.
    pub fn unverified(kind: &str) -> bool {
        matches!(kind, "ocr" | "table" | "preview")
    }

    /// Keeps whole segments that fit in `cap` bytes, shortening the last one
    /// (at a UTF-8 boundary). Returns the kept text length.
    pub fn cap_to(&mut self, text: &[u8], cap: usize) -> usize {
        if text.len() <= cap {
            return text.len();
        }
        let mut end = cap;
        while end > 0 && end < text.len() && (text[end] & 0xC0) == 0x80 {
            end -= 1;
        }
        let mut at = 0usize;
        let mut kept = Vec::new();
        for mut seg in self.segments.drain(..) {
            let sep = usize::from(!kept.is_empty());
            if at + sep >= end {
                break;
            }
            let start = at + sep;
            if start + seg.len > end {
                seg.len = end - start;
                kept.push(seg);
                at = end;
                break;
            }
            at = start + seg.len;
            kept.push(seg);
        }
        self.segments = kept;
        self.truncated = true;
        at
    }
}

/// Splits an anchored payload. `None` when the body is not anchored. A body
/// with the magic but an invalid header yields `(None, rest)`: the text after
/// the header line is still indexed, but without anchors.
pub fn parse_anchored(body: &[u8]) -> Option<(Option<AnchorHeader>, &[u8])> {
    let rest = body.strip_prefix(ANCHORED_MAGIC)?;
    let Some(nl) = rest
        .iter()
        .take(ANCHOR_HEADER_MAX + 1)
        .position(|&b| b == b'\n')
    else {
        return Some((None, b""));
    };
    let (line, text) = (&rest[..nl], &rest[nl + 1..]);
    let Ok(header) = serde_json::from_slice::<AnchorHeader>(line) else {
        return Some((None, text));
    };
    let valid = header.v == 1
        && header.segments.len() <= MAX_ANCHOR_SEGMENTS
        && header.coverage.len() <= 4096
        && header.segments.iter().all(|s| {
            s.label.len() <= ANCHOR_LABEL_MAX
                && !s.label.contains('\n')
                && ANCHOR_KINDS.contains(&s.kind.as_str())
        })
        && {
            // Lengths and `\n` separators must describe the text exactly.
            let mut at = 0usize;
            let mut ok = true;
            for (i, s) in header.segments.iter().enumerate() {
                if i > 0 {
                    ok &= text.get(at) == Some(&b'\n');
                    at += 1;
                }
                at = at.saturating_add(s.len);
                ok &= at <= text.len() && std::str::from_utf8(&text[at - s.len..at]).is_ok();
                if !ok {
                    break;
                }
            }
            ok && at == text.len()
        };
    Some((valid.then_some(header), text))
}

/// How completely the bodies in `content.sqlite` cover the name index
/// (persisted in the additive `state` table, key `coverage`).
///
/// A writer marks the store `Partial` before its first scan of a run and
/// `Complete` only after a scan finished and its queue drained, so a run that
/// is cancelled or killed in between leaves `Partial` on disk for readers and
/// for the next run (which resumes: bodies whose metadata already matches are
/// not read again).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Coverage {
    Complete,
    Partial,
}

impl Coverage {
    pub fn as_str(self) -> &'static str {
        match self {
            Coverage::Complete => "complete",
            Coverage::Partial => "partial",
        }
    }
}

/// `state` keys. `coverage` is `partial`/`complete`; `coverage_generation`
/// counts runs that marked the store partial; `coverage_ms` is the Unix ms of
/// the last change. `fts_rowid_guard` is retained for older clients after an
/// actual audit. The current writer never treats it as a health verdict.
const STATE_COVERAGE: &str = "coverage";
const STATE_EVER_COMPLETE: &str = "coverage_ever_complete";
const STATE_GENERATION: &str = "coverage_generation";
const STATE_COVERAGE_MS: &str = "coverage_ms";
const STATE_FTS_GUARD: &str = "fts_rowid_guard";
// Written in the transaction that checks every posting and coalesces legacy
// origins. Older guard/repair counters are not evidence of this migration.
const STATE_POSTING_AUDIT: &str = "posting_audit_version";
const POSTING_AUDIT_VERSION: &str = "1";
const STATE_FTS_REPAIR_EPOCH: &str = "fts_repair_epoch";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KnownMeta {
    pub mtime_ns: i64,
    pub size: u64,
}

/// A body already capped, redacted and folded by the engine's reader.
/// `existed` is captured during staging, as in `content.zig:Body`; it is a
/// hint only: [`Store::commit_batch`] reads existence from the database.
pub struct PreparedBody<'a> {
    pub path: &'a [u8],
    pub mtime_ns: i64,
    pub size: u64,
    pub file_id: u32,
    pub text: &'a [u8],
    pub existed: bool,
    /// Redacted, unfolded host-extracted text and its anchor header JSON.
    /// `None` removes any stored extracted text for the path.
    pub extracted: Option<(&'a [u8], &'a str)>,
}

#[derive(Debug)]
pub enum ContentError {
    NotFound,
    BadQuery,
    Unsupported,
    Sqlite(rusqlite::Error),
    Io(std::io::Error),
}

impl From<rusqlite::Error> for ContentError {
    fn from(e: rusqlite::Error) -> Self {
        ContentError::Sqlite(e)
    }
}

/// A failed MATCH is a bad query unless SQLite reports the file damaged,
/// which callers must surface instead of treating as "no matches".
fn query_error(e: rusqlite::Error) -> ContentError {
    if crate::health::is_corruption(&e) {
        ContentError::Sqlite(e)
    } else {
        ContentError::BadQuery
    }
}

impl From<std::io::Error> for ContentError {
    fn from(e: std::io::Error) -> Self {
        if e.kind() == std::io::ErrorKind::NotFound {
            ContentError::NotFound
        } else {
            ContentError::Io(e)
        }
    }
}

pub struct Store {
    pub conn: Mutex<Connection>,
    pub max_bytes: u64,
    pub in_memory: bool,
    pub read_only: bool,
    writer_db: Option<PathBuf>,
    pub known: Mutex<HashMap<u64, KnownMeta>>,
    pub delta_log: Option<PathBuf>,
    /// Read-only stores: the database path and its identity at open, so a
    /// long-lived reader notices a writer that replaced the file (rfrust H1).
    pub source: Option<(PathBuf, crate::ro::FileIdentity)>,
}

impl Store {
    /// Checkpoint the writer after its work becomes idle.
    pub fn checkpoint_idle(&self) -> rusqlite::Result<()> {
        if self.read_only {
            return Ok(());
        }
        crate::checkpoint_idle(&self.conn.lock().unwrap())
    }

    pub fn open(
        app_support_dir: Option<&Path>,
        persist: bool,
        max_bytes: u64,
    ) -> Result<Self, ContentError> {
        let cap = if max_bytes == 0 {
            DEFAULT_MAX_BYTES
        } else {
            max_bytes
        };
        let mut conn_opt: Option<Connection> = None;
        let mut in_memory = true;
        if persist
            && let Some(dir) = app_support_dir
            && let Ok(c) = Self::open_file_conn(dir)
        {
            conn_opt = Some(c);
            in_memory = false;
        }
        let conn = match conn_opt {
            Some(c) => c,
            None => {
                let c = Connection::open_in_memory()?;
                Self::init_schema(&c)?;
                c
            }
        };
        let known = Self::load_known(&conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
            max_bytes: cap,
            in_memory,
            read_only: false,
            writer_db: app_support_dir
                .filter(|_| !in_memory)
                .map(|dir| dir.join("index").join(DB_NAME)),
            known: Mutex::new(known),
            delta_log: None,
            source: None,
        })
    }

    /// One-shot read-only open (L-01: no `-wal`/`-shm` sidecars).
    pub fn open_read_only(app_support_dir: &Path) -> Result<Self, ContentError> {
        Self::open_read_only_mode(app_support_dir, crate::ro::Mode::Snapshot)
    }

    /// Read-only open in `mode`; a long-lived reader beside a writer process
    /// passes [`crate::ro::Mode::Shared`] (rfrust H1).
    pub fn open_read_only_mode(
        app_support_dir: &Path,
        mode: crate::ro::Mode,
    ) -> Result<Self, ContentError> {
        let path = app_support_dir.join("index").join(DB_NAME);
        let Some(identity) = crate::ro::FileIdentity::of(&path) else {
            return Err(ContentError::NotFound);
        };
        let conn = crate::ro::open_mode(&path, mode)?;
        let delta_log = Some(app_support_dir.join("index").join("content-delta.log"));
        Ok(Self {
            conn: Mutex::new(conn),
            max_bytes: DEFAULT_MAX_BYTES,
            in_memory: false,
            read_only: true,
            writer_db: None,
            known: Mutex::new(HashMap::new()),
            delta_log,
            source: Some((path, identity)),
        })
    }

    /// A read-only store whose database file was removed or replaced (a
    /// different inode) since it was opened; the caller reopens it.
    pub fn replaced_on_disk(&self) -> bool {
        self.source
            .as_ref()
            .is_some_and(|(path, id)| crate::ro::FileIdentity::of(path) != Some(*id))
    }

    fn open_file_conn(dir: &Path) -> Result<Connection, ContentError> {
        let idx_dir = dir.join("index");
        fs::create_dir_all(&idx_dir)?;
        let path = idx_dir.join(DB_NAME);
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(&path, flags)?;
        Self::init_schema(&conn)?;
        Ok(conn)
    }

    fn init_schema(conn: &Connection) -> Result<(), ContentError> {
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA journal_size_limit=67108864;
             PRAGMA synchronous=NORMAL;
             PRAGMA temp_store=MEMORY;
             PRAGMA cache_size=-4000;",
        )?;
        let version = || conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0));
        let migration = if version()? != DB_VERSION {
            Some(rusqlite::Transaction::new_unchecked(
                conn,
                rusqlite::TransactionBehavior::Immediate,
            )?)
        } else {
            None
        };
        // Recheck under the writer lock: the version, new FTS table and its
        // invalidated audit certificate must become visible together.
        let reset = migration.is_some() && version()? != DB_VERSION;
        if reset {
            conn.execute_batch(&format!(
                "DROP TABLE IF EXISTS body;
                 DROP TABLE IF EXISTS meta;
                 PRAGMA user_version={DB_VERSION};"
            ))?;
        }
        conn.execute_batch(
            concat!(
                "CREATE TABLE IF NOT EXISTS meta (\n",
                "  path TEXT PRIMARY KEY,\n",
                "  mtime_ns INTEGER NOT NULL,\n",
                "  size INTEGER NOT NULL,\n",
                "  indexed_ms INTEGER NOT NULL\n",
                ");\n",
                "CREATE VIRTUAL TABLE IF NOT EXISTS body USING fts5(path UNINDEXED, text, tokenize='trigram', content='', contentless_delete=1);\n",
                // M2-044, additive (no user_version bump): older binaries
                // ignore it; a reader on an older database treats it as empty.
                "CREATE TABLE IF NOT EXISTS extracted (\n",
                "  path TEXT PRIMARY KEY,\n",
                "  mtime_ns INTEGER NOT NULL,\n",
                "  size INTEGER NOT NULL,\n",
                "  anchors TEXT NOT NULL,\n",
                "  text BLOB NOT NULL\n",
                ");\n",
                // Additive (no user_version bump): older binaries ignore it; a
                // reader of a database without it reports unknown coverage.
                "CREATE TABLE IF NOT EXISTS state (\n",
                "  key TEXT PRIMARY KEY,\n",
                "  value TEXT NOT NULL\n",
                ");",
            ),
        )?;
        if reset {
            // A new FTS table must earn its own audit, even if an older schema
            // left a state table in the same SQLite database.
            conn.execute(
                "DELETE FROM state WHERE key IN (?1, ?2, ?3)",
                params![STATE_POSTING_AUDIT, STATE_EVER_COMPLETE, STATE_COVERAGE],
            )?;
        }
        // An empty metadata table starts with partial coverage. It proves
        // nothing about old FTS postings that may have outlived their rows.
        let empty: bool =
            conn.query_row("SELECT NOT EXISTS (SELECT 1 FROM meta)", [], |r| r.get(0))?;
        if empty {
            conn.execute(
                "INSERT OR IGNORE INTO state(key, value) VALUES (?1, 'partial')",
                params![STATE_COVERAGE],
            )?;
        }
        if let Some(tx) = migration {
            tx.commit()?;
        }
        Ok(())
    }

    fn state_value(conn: &Connection, key: &str) -> Option<String> {
        conn.query_row(
            "SELECT value FROM state WHERE key = ?1",
            params![key],
            |r| r.get::<_, String>(0),
        )
        .ok()
    }

    /// Persisted body coverage. `None`: a database from a writer that predates
    /// the `state` table (or no row), which callers treat as complete.
    pub fn coverage(&self) -> Option<Coverage> {
        let guard = self.conn.lock().unwrap();
        match Self::state_value(&guard, STATE_COVERAGE).as_deref() {
            Some("partial") => Some(Coverage::Partial),
            Some("complete") => Some(Coverage::Complete),
            _ => None,
        }
    }

    pub fn has_completed_scan(&self) -> bool {
        self.conn.lock().unwrap().query_row(
            "SELECT EXISTS(SELECT 1 FROM state WHERE (key=?1 AND value='1') OR (key=?2 AND value='complete'))",
            params![STATE_EVER_COMPLETE, STATE_COVERAGE], |r| r.get(0),
        ).unwrap_or(false)
    }

    /// How many runs have marked the store partial (0 when never recorded).
    pub fn coverage_generation(&self) -> u64 {
        let guard = self.conn.lock().unwrap();
        Self::state_value(&guard, STATE_GENERATION)
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    }

    /// Writer only: records `coverage`. Marking `Partial` bumps the
    /// generation. Durable before it returns (its own transaction).
    pub fn set_coverage(&self, coverage: Coverage) -> Result<(), ContentError> {
        if self.read_only {
            return Ok(());
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let guard = self.conn.lock().unwrap();
        guard.execute_batch("BEGIN;")?;
        let result = (|| -> rusqlite::Result<()> {
            let mut put =
                guard.prepare_cached("INSERT OR REPLACE INTO state(key, value) VALUES (?1, ?2)")?;
            // Preserve an older writer's completed scan before changing
            // coverage to partial for this launch's ordinary reconciliation.
            guard.execute(
                "INSERT OR IGNORE INTO state(key,value) SELECT ?1,'1'
                 WHERE ?2='complete' OR EXISTS(SELECT 1 FROM state WHERE key=?3 AND value='complete')",
                params![STATE_EVER_COMPLETE, coverage.as_str(), STATE_COVERAGE],
            )?;
            put.execute(params![STATE_COVERAGE, coverage.as_str()])?;
            put.execute(params![STATE_COVERAGE_MS, now.to_string()])?;
            if coverage == Coverage::Partial {
                let next = Self::state_value(&guard, STATE_GENERATION)
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(0)
                    + 1;
                put.execute(params![STATE_GENERATION, next.to_string()])?;
            }
            guard.execute_batch("COMMIT;")
        })();
        if let Err(error) = result {
            let _ = guard.execute_batch("ROLLBACK;");
            return Err(error.into());
        }
        Ok(())
    }

    /// Count posted document IDs whose FTS5 size and deletion origin are missing.
    pub fn orphan_postings(&self) -> Result<u64, ContentError> {
        let conn = self.conn.lock().unwrap();
        Self::open_vocabulary(&conn)?;
        Ok(Self::orphan_ids(&conn)?.len() as u64)
    }

    fn open_vocabulary(conn: &Connection) -> rusqlite::Result<()> {
        conn.execute_batch(
            "CREATE VIRTUAL TABLE IF NOT EXISTS temp.findit_body_instance
                            USING fts5vocab(main, body, instance)",
        )
    }

    fn orphan_ids(conn: &Connection) -> rusqlite::Result<Vec<i64>> {
        // Gather distinct rowids before consulting docsize, rather than
        // probing the same B-tree for every trigram position in every file.
        conn.prepare(
            "SELECT doc FROM (SELECT DISTINCT doc FROM temp.findit_body_instance)
                      EXCEPT SELECT id FROM body_docsize",
        )?
        .query_map([], |r| r.get(0))?
        .collect()
    }

    /// The unindexed path contributes zero tokens. FTS5 stores the count for
    /// each column as a big-endian base-128 varint (our capped text fits u32).
    fn text_token_count(size: &[u8]) -> Option<u32> {
        let (&path, text) = size.split_first()?;
        if path != 0 || text.is_empty() || text.len() > 5 {
            return None;
        }
        let mut count = 0u32;
        for (i, &byte) in text.iter().enumerate() {
            count = count.checked_mul(128)?.checked_add(u32::from(byte & 127))?;
            if byte & 128 == 0 {
                return (i + 1 == text.len()).then_some(count);
            }
        }
        None
    }

    /// One signed balance per document, initialized with its declared token
    /// count and decremented for each visible trigram position. Trigram emits
    /// one token at each position. A second origin can still have a docsize
    /// row, but its extra terms increase the visible count even if their
    /// offsets overlap. No terms or source text leave SQLite.
    fn inconsistent_posting_ids(conn: &Connection) -> rusqlite::Result<Vec<i64>> {
        let mut balances = HashMap::<i64, i64>::new();
        {
            let mut statement = conn.prepare(
                "SELECT s.id, s.sz, m.rowid FROM body_docsize AS s LEFT JOIN meta AS m ON m.rowid=s.id"
            )?;
            let mut rows = statement.query([])?;
            while let Some(row) = rows.next()? {
                let size = row.get_ref(1)?.as_blob()?;
                let expected = if row.get::<_, Option<i64>>(2)?.is_some() {
                    Self::text_token_count(size)
                } else {
                    None
                };
                // A metadata-less FTS row can be reassigned to another path.
                balances.insert(row.get(0)?, expected.map_or(-1, i64::from));
            }
        }
        // A meta row missing even its FTS size must be eligible for a new scan,
        // whether or not it has surviving postings.
        {
            let mut statement =
                conn.prepare("SELECT rowid FROM meta EXCEPT SELECT id FROM body_docsize")?;
            let rows = statement.query_map([], |row| row.get::<_, i64>(0))?;
            for id in rows {
                balances.insert(id?, -1);
            }
        }
        let mut statement = conn.prepare("SELECT doc FROM temp.findit_body_instance")?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            *balances.entry(row.get(0)?).or_default() -= 1;
        }
        let mut ids: Vec<_> = balances
            .into_iter()
            .filter_map(|(id, balance)| (balance != 0).then_some(id))
            .collect();
        ids.sort_unstable();
        Ok(ids)
    }

    /// A shared reader may use this to observe a committed repair if writing
    /// its request marker failed. Checking a healthy store does not advance it.
    pub fn posting_repair_epoch(&self) -> u64 {
        Self::state_value(&self.conn.lock().unwrap(), STATE_FTS_REPAIR_EPOCH)
            .and_then(|value| value.parse().ok())
            .unwrap_or(0)
    }

    /// A primary-key lookup, independent of the number of body documents and postings.
    pub fn posting_audit_current(&self) -> Result<bool, ContentError> {
        Ok(Self::has_current_audit(&self.conn.lock().unwrap())?)
    }

    fn has_current_audit(conn: &Connection) -> rusqlite::Result<bool> {
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM state WHERE key=?1 AND value=?2)",
            params![STATE_POSTING_AUDIT, POSTING_AUDIT_VERSION],
            |r| r.get(0),
        )
    }

    /// Writer maintenance. Readers continue using the previous WAL snapshot
    /// throughout both the audit and the atomic repair. No source file is read.
    pub fn repair_orphan_postings(&self, on_detected: impl FnOnce()) -> Result<u64, ContentError> {
        if self.read_only {
            return Err(ContentError::Unsupported);
        }
        if let Some(path) = &self.writer_db {
            // Never create/reinitialize a store if it disappeared.
            let conn = Connection::open_with_flags(
                path,
                OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            conn.execute_batch("PRAGMA temp_store=MEMORY")?;
            self.repair_on(&conn, on_detected)
        } else {
            self.repair_on(&self.conn.lock().unwrap(), on_detected)
        }
    }

    fn repair_on(
        &self,
        conn: &Connection,
        on_detected: impl FnOnce(),
    ) -> Result<u64, ContentError> {
        Self::open_vocabulary(conn)?;
        // Reserve the writer before reading the orphan set so no row can be
        // reassigned between discovery and deletion.
        let tx =
            rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
        let first_audit = !Self::has_current_audit(&tx)?;
        let ids = Self::inconsistent_posting_ids(&tx)?;
        if first_audit {
            // This marker rolls back with a failed optimize, repair or commit.
            tx.execute(
                "INSERT OR REPLACE INTO state(key, value) VALUES (?1, ?2)",
                params![STATE_POSTING_AUDIT, POSTING_AUDIT_VERSION],
            )?;
        }
        tx.execute(
            "INSERT OR IGNORE INTO state(key, value) VALUES (?1, '1')",
            [STATE_FTS_GUARD],
        )?;
        if ids.is_empty() {
            // Identical terms can hide an older origin completely. A later
            // deletion tombstones by origin, so first bring all versions into
            // one segment. With one segment already present optimize is a no-op.
            if first_audit {
                tx.execute_batch("INSERT INTO body(body) VALUES ('optimize')")?;
            }
            tx.commit()?;
            return Ok(0);
        }
        on_detected();
        // A regular DELETE cannot see a row without docsize, and the special
        // 'delete' command is unsupported on contentless_delete tables. Give
        // each orphan a disposable entry, then coalesce segments: old and
        // disposable postings now share one segment that the new docsize origin
        // can tombstone. All writes go through FTS5's public interface.
        {
            let mut seed =
                tx.prepare("INSERT OR REPLACE INTO body(rowid, text) VALUES (?1, 'ftsrepair')")?;
            for id in &ids {
                seed.execute([id])?;
            }
        }
        tx.execute_batch("INSERT INTO body(body) VALUES ('optimize')")?;
        let mut evicted = Vec::new();
        {
            let mut body = tx.prepare("DELETE FROM body WHERE rowid = ?1")?;
            let mut extracted = tx.prepare(
                "DELETE FROM extracted WHERE path = (SELECT path FROM meta WHERE rowid = ?1)",
            )?;
            let mut meta = tx.prepare("DELETE FROM meta WHERE rowid = ?1 RETURNING path")?;
            for id in &ids {
                body.execute([id])?;
                extracted.execute([id])?;
                if let Some(row) = meta.query([id])?.next()? {
                    evicted.push(path_hash(
                        row.get_ref(0)?.as_bytes().map_err(rusqlite::Error::from)?,
                    ));
                }
            }
        }
        // An affected metadata row must be eligible for the following scan;
        // other metadata, extracted text and the corresponding cache stay put.
        tx.execute(
            "INSERT INTO state(key,value) VALUES (?1,'1')
                    ON CONFLICT(key) DO UPDATE SET value=CAST(value AS INTEGER)+1",
            [STATE_FTS_REPAIR_EPOCH],
        )?;
        let mut known = self.known.lock().unwrap();
        tx.commit()?;
        for hash in evicted {
            known.remove(&hash);
        }
        Ok(ids.len() as u64)
    }

    fn load_known(conn: &Connection) -> Result<HashMap<u64, KnownMeta>, ContentError> {
        let mut out = HashMap::new();
        let mut stmt = conn.prepare("SELECT path, mtime_ns, size FROM meta")?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let p = r.get_ref(0)?.as_bytes().map_err(rusqlite::Error::from)?;
            let mtime_ns: i64 = r.get(1)?;
            let size_i64: i64 = r.get(2)?;
            out.insert(
                path_hash(p),
                KnownMeta {
                    mtime_ns,
                    size: size_i64.max(0) as u64,
                },
            );
        }
        Ok(out)
    }

    pub fn file_count(&self) -> u32 {
        if self.read_only {
            let guard = self.conn.lock().unwrap();
            return guard
                .query_row::<i64, _, _>("SELECT count(*) FROM meta", [], |r| r.get(0))
                .unwrap_or(0)
                .max(0) as u32;
        }
        self.known.lock().unwrap().len() as u32
    }

    /// Inserts or updates one body in `meta` and FTS5 `body` (folding non-ASCII text
    /// and redacting secrets), and optionally forwards to `sem_store`.
    pub fn put_body(
        &self,
        path: &[u8],
        mtime_ns: i64,
        size: u64,
        file_id: u32,
        raw_body: &[u8],
        sem_store: Option<&semantic::Store>,
    ) -> Result<(), ContentError> {
        if self.read_only {
            return Ok(());
        }
        let p = strip_slash(path);
        let cap = (raw_body.len() as u64).min(self.max_bytes) as usize;
        let mut text = Vec::with_capacity(cap);
        extend_redacted_prefix(&mut text, raw_body, cap);
        fold_body(&mut text, 0);

        let existed = self.known.lock().unwrap().contains_key(&path_hash(p));
        self.commit_batch(
            &[],
            &[PreparedBody {
                path: p,
                mtime_ns,
                size,
                file_id,
                text: &text,
                existed,
                extracted: None,
            }],
            sem_store,
            |_| {},
        )
    }

    /// Removes `path` and any descendants under `path/` from `meta` and FTS5 `body`.
    pub fn forget_path(
        &self,
        path: &[u8],
        sem_store: Option<&semantic::Store>,
    ) -> Result<(), ContentError> {
        self.commit_batch(&[strip_slash(path)], &[], sem_store, |_| {})
    }

    /// Commits removals followed by prepared bodies in one transaction. The
    /// engine reads and prepares up to 64 bodies / 4 MiB without holding this
    /// connection lock. Semantic rows inherit exactly the same body policy.
    /// `inserted` updates worker-only skip/PDF caches before semantic insertion.
    /// It runs under the connection lock and must not acquire the engine lock.
    /// Like Zig, cache/vector changes are not undone if a later SQL row fails.
    pub fn commit_batch(
        &self,
        forgets: &[&[u8]],
        bodies: &[PreparedBody<'_>],
        sem_store: Option<&semantic::Store>,
        inserted: impl FnMut(u64),
    ) -> Result<(), ContentError> {
        self.commit_batch_options(forgets, bodies, sem_store, true, inserted)
    }

    pub fn commit_batch_options(
        &self,
        forgets: &[&[u8]],
        bodies: &[PreparedBody<'_>],
        sem_store: Option<&semantic::Store>,
        embed_bodies: bool,
        mut inserted: impl FnMut(u64),
    ) -> Result<(), ContentError> {
        if self.read_only {
            return Ok(());
        }
        let mut gone_hashes = Vec::new();
        let mut body_updates: Vec<(u64, KnownMeta)> = Vec::with_capacity(bodies.len());
        let guard = self.conn.lock().unwrap();
        guard.execute_batch("BEGIN;")?;
        let result = (|| -> Result<(), rusqlite::Error> {
            let mut find = guard.prepare_cached(
                "SELECT rowid, path FROM meta WHERE path = ?1 OR (path >= ?2 AND path < ?3)",
            )?;
            let mut body_del = guard.prepare_cached("DELETE FROM body WHERE rowid = ?1")?;
            let mut meta_del = guard.prepare_cached("DELETE FROM meta WHERE rowid = ?1")?;
            let mut rowids = Vec::new();
            let mut prefix = Vec::new();
            let mut end = Vec::new();
            for &path in forgets {
                prefix.clear();
                prefix.extend_from_slice(path);
                prefix.push(b'/');
                end.clear();
                end.extend_from_slice(path);
                end.push(b'0');
                rowids.clear();
                {
                    let mut rows =
                        find.query(params![SqlText(path), SqlText(&prefix), SqlText(&end),])?;
                    while let Some(row) = rows.next()? {
                        rowids.push(row.get::<_, i64>(0)?);
                        gone_hashes.push(path_hash(row.get_ref(1)?.as_bytes()?));
                    }
                }
                for &rowid in &rowids {
                    body_del.execute(params![rowid])?;
                    meta_del.execute(params![rowid])?;
                }
                guard
                    .prepare_cached(
                        "DELETE FROM extracted WHERE path = ?1 OR (path >= ?2 AND path < ?3)",
                    )?
                    .execute(params![SqlText(path), SqlText(&prefix), SqlText(&end)])?;
            }
            // meta and FTS are separate tables. A fresh meta row may reuse the
            // ID of an old FTS entry on an upgraded index. REPLACE asks FTS5
            // itself to tombstone the live origin before inserting this body.
            let mut upsert = guard.prepare_cached(
                "INSERT INTO meta(path, mtime_ns, size, indexed_ms) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(path) DO UPDATE SET mtime_ns = excluded.mtime_ns, size = excluded.size, indexed_ms = excluded.indexed_ms
                 RETURNING rowid",
            )?;
            let mut insert = guard.prepare_cached(
                "INSERT OR REPLACE INTO body(rowid, path, text) VALUES (?1, ?2, ?3)",
            )?;
            for body in bodies {
                let indexed_ms = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(0);
                let path = SqlText(body.path);
                let rowid: i64 = upsert.query_row(
                    params![path, body.mtime_ns, body.size as i64, indexed_ms],
                    |row| row.get(0),
                )?;
                insert.execute(params![rowid, path, SqlText(body.text),])?;
                if let Some((text, anchors)) = body.extracted {
                    guard
                        .prepare_cached(
                            "INSERT INTO extracted(path, mtime_ns, size, anchors, text) VALUES (?1, ?2, ?3, ?4, ?5)
                             ON CONFLICT(path) DO UPDATE SET mtime_ns = excluded.mtime_ns, size = excluded.size,
                             anchors = excluded.anchors, text = excluded.text",
                        )?
                        .execute(params![
                            SqlText(body.path),
                            body.mtime_ns,
                            body.size as i64,
                            anchors,
                            text
                        ])?;
                } else {
                    guard
                        .prepare_cached("DELETE FROM extracted WHERE path = ?1")?
                        .execute(params![SqlText(body.path)])?;
                }
                body_updates.push((
                    path_hash(body.path),
                    KnownMeta {
                        mtime_ns: body.mtime_ns,
                        size: body.size,
                    },
                ));
            }
            guard.execute_batch("COMMIT;")?;
            Ok(())
        })();
        if let Err(error) = result {
            let _ = guard.execute_batch("ROLLBACK;");
            return Err(error.into());
        }
        // Equivalent to sqlite3_db_release_memory, without an unsafe boundary.
        let _ = guard.execute_batch("PRAGMA shrink_memory;");
        drop(guard);

        {
            let mut known = self.known.lock().unwrap();
            for &gone in &gone_hashes {
                known.remove(&gone);
            }
            for &(hash, meta) in &body_updates {
                known.insert(hash, meta);
            }
        }
        for &(hash, _) in &body_updates {
            inserted(hash);
        }
        if let Some(sem) = sem_store {
            for &gone in &gone_hashes {
                sem.forget(gone);
            }
            for (body, &(hash, _)) in bodies.iter().zip(&body_updates) {
                if embed_bodies {
                    sem.note_body(hash, body.file_id, body.text);
                } else if body.existed {
                    sem.forget(hash);
                }
            }
        }
        Ok(())
    }

    /// Enumerates one pruning chunk in stable rowid order. The caller may hold
    /// the engine lock; this method never acquires it.
    pub fn meta_paths_after(&self, after: i64) -> Result<Vec<(i64, Vec<u8>)>, ContentError> {
        let guard = self.conn.lock().unwrap();
        let mut statement =
            guard.prepare("SELECT rowid,path FROM meta WHERE rowid>?1 ORDER BY rowid LIMIT 64")?;
        let mut rows = statement.query(params![after])?;
        let mut paths = Vec::with_capacity(BATCH);
        while let Some(row) = rows.next()? {
            let path = row.get_ref(1)?.as_bytes().map_err(rusqlite::Error::from)?;
            paths.push((row.get(0)?, path.to_vec()));
        }
        Ok(paths)
    }

    /// Streams FTS5 matches for `terms` (joined by AND if `all` else OR), resolving
    /// paths against `idx` and passing through `pred` until `limit` survivors are collected.
    pub fn match_ids<F>(
        &self,
        idx: &Index,
        terms: &[&[u8]],
        all: bool,
        limit: usize,
        pred: F,
    ) -> Result<Vec<u32>, ContentError>
    where
        F: FnMut(u32) -> bool,
    {
        self.match_ids_cancellable(idx, terms, all, limit, pred, || false)
    }

    pub fn match_ids_cancellable(
        &self,
        idx: &Index,
        terms: &[&[u8]],
        all: bool,
        limit: usize,
        pred: impl FnMut(u32) -> bool,
        cancelled: impl Fn() -> bool,
    ) -> Result<Vec<u32>, ContentError> {
        self.match_ids_ordered(idx, terms, all, limit, pred, cancelled, true, None)
    }

    /// An unranked read can serve intact documents while FTS postings lack
    /// their size records. Never turn such a posting into a result, even if
    /// a metadata row with the same ID happens to exist.
    #[allow(clippy::too_many_arguments)]
    pub fn match_ids_ordered(
        &self,
        idx: &Index,
        terms: &[&[u8]],
        all: bool,
        limit: usize,
        mut pred: impl FnMut(u32) -> bool,
        cancelled: impl Fn() -> bool,
        ranked: bool,
        progress: Option<Box<dyn Fn() -> bool + Send>>,
    ) -> Result<Vec<u32>, ContentError> {
        if terms.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let expr = build_expr(terms, if all { " AND " } else { " OR " });
        let mut guard = self.conn.lock().unwrap();
        // FTS can rank every candidate inside the first sqlite3_step. Polling
        // between rows alone therefore leaves the next name query waiting.
        // Only this connection owner may install a hook and it clears it before
        // returning the connection to a writer, maintenance task, or later read.
        let interruptible = progress.is_some();
        if interruptible {
            guard.progress_handler(256, progress)?;
        }
        let result = (|| {
            let mut stmt = guard.prepare_cached(if ranked {
            "SELECT meta.path FROM body JOIN meta ON meta.rowid = body.rowid WHERE body MATCH ?1 ORDER BY rank LIMIT ?2"
        } else {
            "SELECT meta.path FROM body JOIN meta ON meta.rowid = body.rowid
             JOIN body_docsize ON body_docsize.id = body.rowid WHERE body MATCH ?1 LIMIT ?2"
        })?;
            let mut rows = stmt.query(params![expr, -1i64]).map_err(query_error)?;
            let mut out = Vec::new();
            let mut seen = 0usize;
            while out.len() < limit && seen < SCAN_ROWS_MAX && !cancelled() {
                seen += 1;
                let Some(r) = rows.next().map_err(query_error)? else {
                    break;
                };
                let p = r
                    .get_ref(0)
                    .map_err(query_error)?
                    .as_bytes()
                    .map_err(|_| ContentError::BadQuery)?;
                let Some(id) = idx.lookup_path(p) else {
                    continue;
                };
                if !pred(id) {
                    continue;
                }
                out.push(id);
            }
            Ok(out)
        })();
        if interruptible {
            guard.progress_handler(0, None::<fn() -> bool>)?;
        }
        if cancelled() {
            return Ok(Vec::new());
        }
        result
    }

    pub fn append_delta_log(&self, op: u8, path: &[u8]) {
        if !self.read_only {
            return;
        }
        let p = strip_slash(path);
        if p.is_empty() || p.contains(&b'\r') || p.contains(&b'\n') {
            return;
        }
        let Some(ref log_path) = self.delta_log else {
            return;
        };
        let Ok(mut file) = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(log_path)
        else {
            return;
        };
        let end = file.metadata().map(|m| m.len()).unwrap_or(0);
        if end > DELTA_LOG_CAP {
            let _ = file.set_len(0);
            let _ = file.seek(SeekFrom::Start(0));
        } else {
            let _ = file.seek(SeekFrom::Start(end));
        }
        let mut line = Vec::with_capacity(p.len() + 2);
        line.push(op);
        line.extend_from_slice(p);
        line.push(b'\n');
        let _ = file.write_all(&line);
    }
}

/// Content terms of `raw_query`: positive `content:` values, else plain atoms.
pub fn snippet_terms(raw_query: &[u8], now_ns: i64) -> Vec<Vec<u8>> {
    parse_snippet_query(raw_query, now_ns).0
}

fn parse_snippet_query(raw_query: &[u8], now_ns: i64) -> (Vec<Vec<u8>>, bool) {
    let mut q = Query::default();
    q.parse(raw_query, now_ns, &mut || 0);
    let mut terms: Vec<Vec<u8>> = Vec::new();
    for f in q.filter_list() {
        if let FilterKind::Content(ct) = f.kind
            && !f.neg
        {
            terms.push(q.slice(ct.text).to_vec());
        }
    }
    let plain = terms.is_empty();
    if plain {
        for a in q.positive_iter() {
            let atom = q.atom_text(a);
            if !terms.iter().any(|term| term == atom) {
                terms.push(atom.to_vec());
            }
        }
    }
    (terms, plain)
}

/// One matching line: 1-based line number, byte offset of the line start,
/// 0-based raw column of the first match, and the shown window.
struct LineHit<'a> {
    line: u32,
    line_start: usize,
    col: usize,
    shown: &'a [u8],
    words: u32,
}

fn source_order_lines<'a>(text: &'a [u8], terms: &[Vec<u8>], cap: usize) -> Vec<LineHit<'a>> {
    let mut out = Vec::new();
    let mut line_start = 0usize;
    for (idx0, line0) in text.split(|&b| b == b'\n').enumerate() {
        let this_start = line_start;
        line_start += line0.len() + 1;
        if out.len() >= cap {
            break;
        }
        let mut line = line0;
        while line.last() == Some(&b'\r') {
            line = &line[..line.len() - 1];
        }
        let mut best: Option<usize> = None;
        if line.len() <= SNIPPET_FOLD_MAX && has_non_ascii(line) {
            let mut fb = vec![0u8; 4 * line.len()];
            let mut fm = vec![0u16; fb.len() + 1];
            let mut mapped = false;
            let fl = fold::fold_map(&mut fb, line, &mut fm, &mut mapped);
            let fl_len = fl.len();
            for t in terms {
                if t.is_empty() || t.len() > fl_len {
                    continue;
                }
                if let Some(p) = fl.windows(t.len()).position(|w| w == t.as_slice()) {
                    let r = fold::raw_range(&fm, fl_len, mapped, p, t.len());
                    if best.is_none_or(|b| r.start < b) {
                        best = Some(r.start);
                    }
                }
            }
        } else {
            for t in terms {
                if t.is_empty() || t.len() > line.len() {
                    continue;
                }
                if let Some(p) = line
                    .windows(t.len())
                    .position(|w| w.eq_ignore_ascii_case(t))
                    && best.is_none_or(|b| p < b)
                {
                    best = Some(p);
                }
            }
        }
        let Some(col) = best else {
            continue;
        };
        let (win_start, win_end) = snippet_window(line, col);
        let mut shown = &line[win_start..win_end];
        if win_end == line.len() {
            while let Some(&b) = shown.last() {
                if b == b' ' || b == b'\t' {
                    shown = &shown[..shown.len() - 1];
                } else {
                    break;
                }
            }
        }
        out.push(LineHit {
            line: (idx0 + 1) as u32,
            line_start: this_start,
            words: 0,
            col,
            shown,
        });
    }
    out
}

fn word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn short_word_at(line: &[u8], pos: usize, end: usize) -> bool {
    let mut lo = pos.saturating_sub(1);
    while lo > 0 && pos - lo < 4 && line[lo] & 0xc0 == 0x80 {
        lo -= 1;
    }
    let mut hi = (end + 1).min(line.len());
    while hi < line.len() && hi - end < 4 && line[hi] & 0xc0 == 0x80 {
        hi += 1;
    }
    let before = std::str::from_utf8(&line[lo..pos])
        .ok()
        .and_then(|s| s.chars().next());
    let after = std::str::from_utf8(&line[end..hi])
        .ok()
        .and_then(|s| s.chars().next());
    !before.is_some_and(word_char) && !after.is_some_and(word_char)
}

/// Literal operators retain source order. For a plain query, consider every
/// matching line before applying the snippet cap so a late code can beat the cover.
fn scan_lines<'a>(
    text: &'a [u8],
    terms: &[Vec<u8>],
    cap: usize,
    ranked: bool,
    page_at: impl Fn(usize) -> Option<u32>,
) -> Vec<LineHit<'a>> {
    if !ranked {
        return source_order_lines(text, terms, cap);
    }
    let short_mask = terms.iter().enumerate().fold(0u32, |mask, (i, term)| {
        if std::str::from_utf8(term).is_ok_and(|s| s.chars().count() < 3) {
            mask | (1 << i)
        } else {
            mask
        }
    });
    let mut out = Vec::new();
    let mut pages = HashMap::<u32, u32>::new();
    let mut line_start = 0;
    for (line_number, raw) in text.split(|&b| b == b'\n').enumerate() {
        let start = line_start;
        line_start += raw.len() + 1;
        let line = raw.trim_ascii_end();
        let mut mapped = false;
        let mut folded = Vec::new();
        let mut offsets = Vec::new();
        let haystack = if line.len() <= SNIPPET_FOLD_MAX && has_non_ascii(line) {
            folded.resize(4 * line.len(), 0);
            offsets.resize(folded.len() + 1, 0);
            fold::fold_map(&mut folded, line, &mut offsets, &mut mapped)
        } else {
            line
        };
        let mut found = 0;
        let mut first = None;
        for (i, term) in terms.iter().enumerate() {
            if term.is_empty() || term.len() > haystack.len() {
                continue;
            }
            let bit = 1u32 << i;
            let short = short_mask & bit != 0;
            for (pos, _) in haystack
                .windows(term.len())
                .enumerate()
                .filter(|(_, w)| w.eq_ignore_ascii_case(term))
            {
                let range = if mapped {
                    {
                        let r = fold::raw_range(&offsets, haystack.len(), true, pos, term.len());
                        r.start..r.start + r.len
                    }
                } else {
                    pos..pos + term.len()
                };
                if short && !short_word_at(line, range.start, range.end) {
                    continue;
                }
                found |= bit;
                // For equally informative lines, centre the context on the short code.
                let key = (!short, range.start);
                first = Some(first.map_or(key, |previous| key.min(previous)));
                break;
            }
        }
        let Some((_, col)) = first else { continue };
        *pages.entry(page_at(start + col).unwrap_or(0)).or_default() |= found;
        let (lo, hi) = snippet_window(line, col);
        out.push(LineHit {
            line: (line_number + 1) as u32,
            line_start: start,
            col,
            shown: &line[lo..hi],
            words: found,
        });
    }
    {
        let order = |hit: &LineHit| {
            let page = pages[&page_at(hit.line_start + hit.col).unwrap_or(0)];
            (
                std::cmp::Reverse((
                    page.count_ones(),
                    (page & short_mask).count_ones(),
                    hit.words.count_ones(),
                    (hit.words & short_mask).count_ones(),
                )),
                hit.line,
            )
        };
        if out.len() > cap {
            out.select_nth_unstable_by_key(cap, &order);
            out.truncate(cap);
        }
        out.sort_unstable_by_key(order);
    }
    out
}

fn truncated_notice() -> Snippet {
    Snippet {
        line: 0,
        col: 1,
        text: "body truncated".to_string(),
        ..Snippet::default()
    }
}

/// Computes `findit_engine_content_snippets` JSON for `path` and `raw_query`.
pub fn snippets_json_for_path(
    path: &Path,
    raw_query: &[u8],
    max_bytes: u64,
    now_ns: i64,
) -> Result<String, ContentError> {
    let terms = snippet_terms(raw_query, now_ns);
    if terms.is_empty() {
        return Ok("[]".to_string());
    }
    if is_extracted_name(path.to_string_lossy().as_bytes()) {
        return Ok("[]".to_string());
    }
    let f = File::open(path).map_err(|_| ContentError::NotFound)?;
    snippets_json_for_file(f, raw_query, max_bytes, now_ns)
}

/// [`snippets_json_for_path`] over a file the caller already opened and
/// verified (rfrust item 5: the engine opens with `O_NOFOLLOW` and checks the
/// descriptor's identity, so a path swapped for a symlink after the check
/// cannot redirect the read). Only reads through `f`.
pub fn snippets_json_for_file(
    mut f: File,
    raw_query: &[u8],
    max_bytes: u64,
    now_ns: i64,
) -> Result<String, ContentError> {
    let (terms, plain) = parse_snippet_query(raw_query, now_ns);
    if terms.is_empty() {
        return Ok("[]".to_string());
    }
    let meta = f.metadata().map_err(|_| ContentError::NotFound)?;
    if !meta.is_file() {
        return Err(ContentError::NotFound);
    }
    let cap = if max_bytes == 0 {
        DEFAULT_MAX_BYTES
    } else {
        max_bytes
    };
    let file_size = meta.len();
    let limit = file_size.min(cap) as usize;
    // rfrust L1: read past the cap so a secret cut by it is still recognised.
    let window = file_size.min(cap.saturating_add(REDACT_LOOKAHEAD as u64)) as usize;
    let mut text = vec![0u8; window];
    let mut got = 0usize;
    while got < window {
        let Ok(k) = f.read(&mut text[got..]) else {
            break;
        };
        if k == 0 {
            break;
        }
        got += k;
    }
    text.truncate(got);
    // I-1: live plain-text snippets show the same redacted bytes the index
    // holds; redaction keeps the length, so lines and columns are unchanged.
    redact_secrets(&mut text);
    text.truncate(limit);

    let truncated = file_size > cap;
    let snippet_cap = if truncated {
        MAX_SNIPPETS - 1
    } else {
        MAX_SNIPPETS
    };
    let mut out: Vec<Snippet> =
        scan_lines(&text, &terms, snippet_cap, plain && terms.len() > 1, |_| {
            None
        })
        .into_iter()
        .map(|hit| Snippet {
            line: hit.line,
            col: (hit.col + 1) as u32,
            text: lossy_utf8(hit.shown),
            ..Snippet::default()
        })
        .collect();
    if truncated && !out.is_empty() {
        out.push(truncated_notice());
    }
    Ok(serde_json::to_string(&out).unwrap_or_else(|_| "[]".to_string()))
}

/// Snippets over stored host-extracted text, each with its logical/page
/// anchor. Byte offsets in `header` describe `text` exactly (validated on
/// insert). Shared by the FFI, `findit snippets` and the MCP bridge.
pub fn extracted_snippets(text: &[u8], header: &AnchorHeader, terms: &[Vec<u8>]) -> Vec<Snippet> {
    document_snippets(text, header, terms, false)
}

fn document_snippets(
    text: &[u8],
    header: &AnchorHeader,
    terms: &[Vec<u8>],
    ranked: bool,
) -> Vec<Snippet> {
    let mut starts = Vec::with_capacity(header.segments.len());
    let mut at = 0usize;
    for (i, seg) in header.segments.iter().enumerate() {
        if i > 0 {
            at += 1;
        }
        starts.push(at);
        at += seg.len;
    }
    let cap = if header.truncated {
        MAX_SNIPPETS - 1
    } else {
        MAX_SNIPPETS
    };
    let mut out: Vec<Snippet> = scan_lines(text, terms, cap, ranked, |offset| {
        starts
            .partition_point(|&s| s <= offset)
            .checked_sub(1)
            .and_then(|i| header.segments[i].page)
    })
    .into_iter()
    .map(|hit| {
        let offset = hit.line_start + hit.col;
        let seg = starts
            .partition_point(|&s| s <= offset)
            .checked_sub(1)
            .and_then(|i| header.segments.get(i));
        Snippet {
            line: hit.line,
            col: (hit.col + 1) as u32,
            text: lossy_utf8(hit.shown),
            anchor: seg.map(|s| s.label.clone()),
            page: seg.and_then(|s| s.page),
            origin: seg.filter(|s| s.kind != "text").map(|s| s.kind.clone()),
            unverified: seg.is_some_and(|s| AnchorHeader::unverified(&s.kind)),
        }
    })
    .collect();
    if header.truncated && !out.is_empty() {
        out.push(truncated_notice());
    }
    out
}

impl Store {
    /// Stored host-extracted text for `path`, only when its stamp still equals
    /// the file's current `(mtime_ns, size)`. Stale or missing text is `None`
    /// so a changed document never shows an old passage.
    pub fn extracted_text(
        &self,
        path: &[u8],
        current: KnownMeta,
    ) -> Result<Option<(AnchorHeader, Vec<u8>)>, ContentError> {
        let guard = self.conn.lock().unwrap();
        // A read-only connection to a database written before this table
        // existed has nothing stored.
        let Ok(mut stmt) = guard
            .prepare_cached("SELECT mtime_ns, size, anchors, text FROM extracted WHERE path = ?1")
        else {
            return Ok(None);
        };
        let mut rows = stmt.query(params![SqlText(strip_slash(path))])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        let mtime_ns: i64 = row.get(0)?;
        let size: i64 = row.get(1)?;
        if !meta_matches(mtime_ns, size.max(0) as u64, current.mtime_ns, current.size) {
            return Ok(None);
        }
        let anchors: String = row.get(2)?;
        let text: Vec<u8> = row.get(3)?;
        let Ok(header) = serde_json::from_str::<AnchorHeader>(&anchors) else {
            return Ok(None);
        };
        Ok(Some((header, text)))
    }

    /// `findit_engine_content_snippets` JSON for a host-extracted document.
    pub fn extracted_snippets_json(
        &self,
        path: &[u8],
        current: KnownMeta,
        raw_query: &[u8],
        now_ns: i64,
    ) -> Result<String, ContentError> {
        let (terms, plain) = parse_snippet_query(raw_query, now_ns);
        if terms.is_empty() {
            return Ok("[]".to_string());
        }
        let Some((header, text)) = self.extracted_text(path, current)? else {
            return Ok("[]".to_string());
        };
        let out = document_snippets(&text, &header, &terms, plain && terms.len() > 1);
        Ok(serde_json::to_string(&out).unwrap_or_else(|_| "[]".to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_passage_rank_uses_all_pages_and_bounds_short_codes() {
        let cover = "Boiler at home\n".repeat(45);
        let table = "Boiler maintenance\nE42 and XE4 are different codes.\nE4 — Low pressure.";
        let header = AnchorHeader {
            v: 1,
            truncated: false,
            coverage: String::new(),
            segments: [(cover.as_str(), 1), (table, 31)]
                .into_iter()
                .map(|(s, page)| AnchorSegment {
                    label: format!("Page {page}"),
                    page: Some(page),
                    kind: "text".to_string(),
                    len: s.len(),
                })
                .collect(),
        };
        let text = format!("{cover}\n{table}");
        let terms = snippet_terms(b"boiler E4", 0);
        let hits = document_snippets(text.as_bytes(), &header, &terms, true);
        assert_eq!(hits[0].page, Some(31));
        assert_eq!(hits[0].text, "E4 — Low pressure.");
        assert!(!hits.iter().any(|h| h.text.contains("E42")));
        assert_eq!(
            extracted_snippets(text.as_bytes(), &header, &terms)[0].page,
            Some(1)
        );
        assert!(!short_word_at("áE4".as_bytes(), 2, 4));
    }

    #[test]
    fn text_extension_allowlist_and_binary_sniff() {
        assert!(is_text_ext(b"notes.md"));
        assert!(is_text_ext(b"Main.SWIFT"));
        assert!(is_text_ext(b"App.svelte"));
        assert!(is_text_ext(b"build.gradle"));
        assert!(is_text_ext(b"doc.markdown"));
        assert!(!is_text_ext(b"photo.png"));
        assert!(!is_text_ext(b".env"));
        assert!(!is_text_ext(b"Makefile"));
        assert!(!is_text_ext(b"file.toolongextensionx"));
        assert!(!looks_binary(b"hello\nworld"));
        assert!(looks_binary(b"PK\x03\x04\x00\x00"));
    }

    #[test]
    fn secret_basenames_are_content_only() {
        assert!(is_secret_name(b"id_rsa"));
        assert!(is_secret_name(b"/home/a/.ssh/id_ed25519"));
        assert!(is_secret_name(b"ID_ECDSA"));
        assert!(is_secret_name(b"credentials.json"));
        assert!(is_secret_name(b".env"));
        assert!(is_secret_name(b"foo.env"));
        assert!(is_secret_name(b"Foo.ENV"));
        assert!(is_secret_name(b"a.pem"));
        assert!(is_secret_name(b"b.KEY"));
        assert!(is_secret_name(b"c.p12"));
        assert!(!is_secret_name(b"notes.txt"));
        assert!(!is_secret_name(b"id_rsa.pub"));
        assert!(!is_secret_name(b".env.local"));
        assert!(!is_secret_name(b"credentials.json.bak"));
    }

    /// rfrust L1: capping before redaction leaked the start of a secret cut
    /// by the cap; redacting the look-ahead window first does not.
    #[test]
    fn capped_text_and_snippets_do_not_leak_a_secret_cut_by_the_cap() {
        let body = format!("{} AKIAABCDEFGHIJKLMNOP tail\n", "word ".repeat(4));
        let at = body.find("AKIA").unwrap();
        for cap in at + 2..at + 20 {
            let mut out = b"keep".to_vec();
            extend_redacted_prefix(&mut out, body.as_bytes(), cap);
            assert_eq!(out.len(), 4 + cap);
            assert!(out.starts_with(b"keepword "));
            assert!(!String::from_utf8_lossy(&out).contains("AK"), "cap {cap}");
        }
        let mut short = Vec::new();
        extend_redacted_prefix(&mut short, b"abc", 10);
        assert_eq!(short, b"abc");
        // Live snippets read a file prefix of `max_bytes`.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cut.txt");
        std::fs::write(&path, format!("needle {}\nmore\n", "AKIAABCDEFGHIJKLMNOP")).unwrap();
        for cap in 9u64..26 {
            let json = snippets_json_for_path(&path, b"content:needle", cap, 0).unwrap();
            assert!(json.contains("needle"), "{json}");
            assert!(!json.contains("AK"), "cap {cap}: {json}");
        }
    }

    #[test]
    fn redact_secrets_blanks_tokens_and_private_key_blocks() {
        // AKIA ids need the exact AKIA + 16 [A-Z0-9] shape (AWS's documented example).
        let mut raw = b"budget ghp_SuperSecret tail sk-ant-abcdef AKIAIOSFODNN7EXAMPLE more BEGIN PRIVATE KEY\nAAAASECRET\nEND PRIVATE KEY tail".to_vec();
        let len = raw.len();
        redact_secrets(&mut raw);
        assert_eq!(raw.len(), len);
        let s = String::from_utf8(raw).unwrap();
        assert!(s.contains("budget"));
        assert!(s.contains("tail"));
        assert!(s.contains("more"));
        assert!(!s.contains("ghp_"));
        assert!(!s.contains("SuperSecret"));
        assert!(!s.contains("sk-ant-"));
        assert!(!s.contains("AKIA"));
        assert!(!s.contains("AAAASECRET"));
        assert!(!s.contains("BEGIN PRIVATE KEY"));
        assert!(!s.contains("END PRIVATE KEY"));
    }

    /// Redacts `input` and checks the length is kept, every canary is gone
    /// and every `kept` fragment survives byte for byte.
    fn assert_redacted(input: &str, canaries: &[&str], kept: &[&str]) -> String {
        let mut raw = input.as_bytes().to_vec();
        redact_secrets(&mut raw);
        assert_eq!(raw.len(), input.len(), "length changed: {input:?}");
        let s = String::from_utf8(raw).expect("redaction keeps UTF-8 valid");
        for canary in canaries {
            assert!(!s.contains(canary), "{canary:?} survived in {s:?}");
        }
        for k in kept {
            assert!(s.contains(k), "{k:?} lost in {s:?}");
        }
        s
    }

    #[test]
    fn redact_secrets_blanks_every_pem_private_key_label() {
        for label in [
            "PRIVATE KEY",
            "RSA PRIVATE KEY",
            "EC PRIVATE KEY",
            "DSA PRIVATE KEY",
            "OPENSSH PRIVATE KEY",
            "ENCRYPTED PRIVATE KEY",
            "PGP PRIVATE KEY BLOCK",
        ] {
            let input = format!(
                "before line\n-----BEGIN {label}-----\nFICTIONALKEYMATERIAL0000\nmore0000\n-----END {label}-----\nafter line\n"
            );
            let s = assert_redacted(
                &input,
                &["BEGIN", "FICTIONALKEYMATERIAL", "more0000", "END", "-----"],
                &["before line\n", "\nafter line\n"],
            );
            assert_eq!(s.lines().count(), input.lines().count(), "{label}");
        }
        // A missing END still blanks a bounded span, never the whole body.
        let mut raw = b"x -----BEGIN RSA PRIVATE KEY-----\nFICTIONAL".to_vec();
        raw.extend(std::iter::repeat_n(b'A', 20_000));
        raw.extend_from_slice(b" tailword");
        redact_secrets(&mut raw);
        assert!(!raw.windows(9).any(|w| w == b"FICTIONAL"));
        assert!(raw.ends_with(b"AAAA tailword"));
        // A public key or certificate is not a private key.
        assert_redacted(
            "-----BEGIN PUBLIC KEY-----\nMIIBFICTIONAL\n-----END PUBLIC KEY-----",
            &[],
            &["-----BEGIN PUBLIC KEY-----", "MIIBFICTIONAL"],
        );
    }

    #[test]
    fn redact_secrets_blanks_vendor_token_shapes() {
        let canaries = [
            concat!("ghp", "_FICTIONALCANARY0000000000000000000000"),
            concat!("gho", "_FICTIONALCANARY0000000000000000000000"),
            concat!("ghu", "_FICTIONALCANARY0000000000000000000000"),
            concat!("ghs", "_FICTIONALCANARY0000000000000000000000"),
            concat!("ghr", "_FICTIONALCANARY0000000000000000000000"),
            concat!("github_pat", "_11FICTIONAL0_CANARY000000000000"),
            concat!("xox", "b-000000000000-FICTIONALCANARY"),
            concat!("xox", "p-000000000000-FICTIONALCANARY"),
            concat!("xox", "a-2-FICTIONALCANARY"),
            concat!("xox", "r-FICTIONALCANARY00"),
            concat!("xox", "s-FICTIONALCANARY00"),
            concat!("xapp", "-1-A0000000000-FICTIONALCANARY"),
            concat!("sk_", "live_FICTIONALCANARY000000000000"),
            concat!("rk_", "live_FICTIONALCANARY000000000000"),
            concat!("sk_", "test_FICTIONALCANARY000000000000"),
            concat!("rk_", "test_FICTIONALCANARY000000000000"),
            concat!("sk-ant-", "api03-FICTIONALCANARY-0000"),
            concat!("sk-proj-", "FICTIONALCANARY0000"),
            concat!("sk-", "FICTIONALCANARY0000000000000000"),
            concat!("AKIA", "IOSFODNN7EXAMPLE"),
            concat!("ASIA", "IOSFODNN7EXAMPLE"),
            concat!("AIza", "FICTIONALCANARY00000000000000000000"),
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJmaWN0aW9uYWwifQ.FICTIONALSIGNATURE00",
        ];
        for canary in canaries {
            for wrap in [
                "{}",
                "key=\"{}\"",
                "({})",
                "<{}>",
                "x {}, y",
                "'{}';",
                "\n{}\n",
            ] {
                let input = format!("start {} end", wrap.replace("{}", canary));
                assert_redacted(&input, &[canary], &["start ", " end"]);
            }
        }
        // Several secrets on one line all go; the words between them stay.
        let line = concat!(
            "one ", "ghp", "_FICTIONALCANARY0000000000000000000000 two ",
            "AKIA", "IOSFODNN7EXAMPLE three ",
            "xox", "b-000000000000-FICTIONALCANARY four ",
            "sk_", "live_FICTIONALCANARY000000000000 five"
        );
        let s = assert_redacted(
            line,
            &["ghp_", "AKIA", "xoxb-", "sk_live_", "FICTIONAL"],
            &["one ", " two ", " three ", " four ", " five"],
        );
        assert!(!s.contains('\n'));
    }

    #[test]
    fn redact_secrets_blanks_bearer_and_assignment_values_but_keeps_keys() {
        assert_redacted(
            "curl -H 'Authorization: Bearer FICTIONAL0CANARY0TOKEN' https://example.invalid",
            &["FICTIONAL0CANARY0TOKEN"],
            &["Authorization: Bearer ", "' https://example.invalid"],
        );
        assert_redacted(
            "Authorization: bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJmaWN0aW9uYWwifQ.FICTIONALSIGNATURE00\n",
            &["eyJhbGci", "FICTIONALSIGNATURE00"],
            &["Authorization: bearer "],
        );
        let cases: &[(&str, &str, &[&str])] = &[
            (
                "password=hunter2FICTIONAL",
                "hunter2FICTIONAL",
                &["password="],
            ),
            (
                "Password: hunter2FICTIONAL\nnext",
                "hunter2FICTIONAL",
                &["Password: ", "\nnext"],
            ),
            (
                "DB_PASSWORD='fictional pass phrase' # c",
                "fictional pass phrase",
                &["DB_PASSWORD='", "' # c"],
            ),
            (
                "\"api_key\": \"FICTIONALAPIKEY0\",",
                "FICTIONALAPIKEY0",
                &["\"api_key\": \"", "\","],
            ),
            (
                "apikey := FICTIONALAPIKEY1;",
                "FICTIONALAPIKEY1",
                &["apikey := ", ";"],
            ),
            (
                "x-api-key: FICTIONALAPIKEY2",
                "FICTIONALAPIKEY2",
                &["x-api-key: "],
            ),
            (
                "passwd => \"FICTIONAL\\\"ESC\"",
                "FICTIONAL\\\"ESC",
                &["passwd => \""],
            ),
            (
                "pwd=FICTIONALPWD&user=bob",
                "FICTIONALPWD",
                &["pwd=", "&user=bob"],
            ),
            (
                "SECRET = FICTIONALSECRET",
                "FICTIONALSECRET",
                &["SECRET = "],
            ),
            (
                "client_secret: FICTIONALCLIENT",
                "FICTIONALCLIENT",
                &["client_secret: "],
            ),
            (
                "access_token=FICTIONALACCESS",
                "FICTIONALACCESS",
                &["access_token="],
            ),
            (
                "AUTH_TOKEN=FICTIONALAUTH",
                "FICTIONALAUTH",
                &["AUTH_TOKEN="],
            ),
            (
                "private_key = FICTIONALPRIV",
                "FICTIONALPRIV",
                &["private_key = "],
            ),
            (
                "aws_secret_access_key = wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY\n",
                "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
                &["aws_secret_access_key = ", "\n"],
            ),
            (
                "spring.datasource.password=FICTIONALSPRING",
                "FICTIONALSPRING",
                &["spring.datasource.password="],
            ),
            (
                "password = \"Pässwörd\" ok",
                "Pässwörd",
                &["password = \"", "\" ok"],
            ),
        ];
        for (input, secret, kept) in cases {
            assert_redacted(input, &[secret], kept);
        }
        // The value is capped; nothing past 512 bytes is touched.
        let long = format!("password={}", "F".repeat(600));
        let mut raw = long.clone().into_bytes();
        redact_secrets(&mut raw);
        assert_eq!(raw.len(), long.len());
        assert!(raw[9..9 + 512].iter().all(|&b| b == b' '));
        assert!(raw[9 + 512..].iter().all(|&b| b == b'F'));
    }

    #[test]
    fn redact_secrets_leaves_prose_and_code_untouched() {
        let prose = "The risk-free rate and task_live_x flags. The eyJ prefix alone, \
                     AKIAX and AKIAIOSFODNN7EXAMPLEX123 are not key ids; sk-short; disk-backup-2024 \
                     and xoxbox stay. The bearer of good news, Bearer token. \
                     Passwords are hashed; password_hint: blue; the password field is empty: \
                     password = \"\" and secret: \n-----BEGIN CERTIFICATE-----\nMIIFICTIONAL\n\
                     -----END CERTIFICATE-----\nfn ghp(x: u32) -> u32 { x }\n\
                     let secretary = load(); // secretary: Jane\nsearch api keys in docs\n";
        let mut raw = prose.as_bytes().to_vec();
        redact_secrets(&mut raw);
        assert_eq!(String::from_utf8(raw).unwrap(), prose);
        let code = "fn main() {\n    let total = items.iter().map(|i| i.price).sum::<u64>();\n    \
                    println!(\"{total}\");\n}\nSELECT * FROM users WHERE id = 7;\n\
                    {\"name\": \"Résumé\", \"tags\": [\"sk\", \"gh\"]}\n";
        let mut raw = code.as_bytes().to_vec();
        redact_secrets(&mut raw);
        assert_eq!(String::from_utf8(raw).unwrap(), code);
    }

    #[test]
    fn eml_is_host_extracted_and_never_read_as_text() {
        for name in [b"/x/Mail.EML".as_slice(), b"/x/reply.eml", b"thread.Eml"] {
            assert!(is_extracted_name(name), "{}", String::from_utf8_lossy(name));
            assert!(!is_text_candidate(path_basename(name)));
            assert!(!is_text_ext(name));
        }
        assert!(!is_extracted_name(b"/x/.eml"));
        assert!(!is_extracted_name(b"/x/mail.emlx"));
        assert!(is_extracted_name(b"/x/Report.DOCX"));
    }

    #[test]
    fn live_snippets_are_redacted_with_offsets_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt");
        std::fs::write(
            &path,
            "budget ghp_FICTIONALCANARY0000000000000000000000 budgetword\n",
        )
        .unwrap();
        let json = snippets_json_for_path(&path, b"content:budgetword", 0, 0).unwrap();
        assert!(!json.contains("ghp_"), "{json}");
        assert!(!json.contains("FICTIONALCANARY"), "{json}");
        assert!(json.contains("budgetword"), "{json}");
        let snippets: Vec<Snippet> = serde_json::from_str(&json).unwrap();
        assert_eq!(snippets.len(), 1);
        assert_eq!(snippets[0].line, 1);
        assert_eq!(snippets[0].col, 50);
    }

    #[test]
    fn dataless_skip_matches_only_an_unchanged_mtime_and_size() {
        assert!(meta_matches(10, 20, 10, 20));
        assert!(!meta_matches(10, 20, 11, 20));
        assert!(!meta_matches(10, 20, 10, 21));
    }

    #[test]
    fn fold_body_ascii_untouched_non_ascii_folded_in_place() {
        let mut out = b"HEAD\nPlain ASCII Body\n".to_vec();
        fold_body(&mut out, 5);
        assert_eq!(b"HEAD\nPlain ASCII Body\n", out.as_slice());

        out.truncate(5);
        out.extend_from_slice("my R\u{e9}sum\u{e9} and na\u{ef}ve Stra\u{df}e\n".as_bytes());
        fold_body(&mut out, 5);
        assert_eq!(b"HEAD\nmy resume and naive strasse\n", out.as_slice());
    }

    #[test]
    fn fts_expression_quoting() {
        let terms: &[&[u8]] = &[b"budget", b"say \"hi\""];
        let s = build_expr(terms, " AND ");
        assert_eq!("\"budget\" AND \"say \"\"hi\"\"\"", s);
    }

    #[test]
    fn prepared_batches_keep_full_metadata_and_remove_only_the_subtree() {
        let store = Store::open(None, false, 3).unwrap();
        let bodies = [
            PreparedBody {
                path: b"/root/note.txt",
                mtime_ns: 7,
                size: 100,
                file_id: 1,
                text: b"prepared prefix",
                existed: false,
                extracted: None,
            },
            PreparedBody {
                path: b"/root2/note.txt",
                mtime_ns: 9,
                size: 200,
                file_id: 2,
                text: b"other",
                existed: false,
                extracted: None,
            },
        ];
        store.commit_batch(&[], &bodies, None, |_| {}).unwrap();
        assert_eq!(store.file_count(), 2);
        assert_eq!(
            store
                .known
                .lock()
                .unwrap()
                .get(&path_hash(b"/root/note.txt")),
            Some(&KnownMeta {
                mtime_ns: 7,
                size: 100
            }),
        );
        // Prepared data has already been capped before folding; the store
        // must not cap a second time when folding expands its byte length.
        let hits: i64 = store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT count(*) FROM body WHERE body MATCH 'prefix'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(hits, 1);
        store.commit_batch(&[b"/root"], &[], None, |_| {}).unwrap();
        assert_eq!(store.file_count(), 1);
        assert_eq!(store.meta_paths_after(0).unwrap()[0].1, b"/root2/note.txt");
    }

    fn ranked_match_ok(store: &Store, term: &str) -> rusqlite::Result<usize> {
        let guard = store.conn.lock().unwrap();
        let mut stmt = guard.prepare("SELECT rowid FROM body WHERE body MATCH ?1 ORDER BY rank")?;
        let rows = stmt.query_map(params![format!("\"{term}\"")], |r| r.get::<_, i64>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map(|v| v.len())
    }

    /// The callback interrupts FTS during the first ranked step. The interrupted
    /// read yields no rows, and the next read on the same connection completes.
    #[test]
    fn superseded_rank_interrupts_sqlite_before_first_row_and_clears_hook() {
        use std::cell::Cell;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        let store = Store::open(None, false, 0).unwrap();
        store
            .conn
            .lock()
            .unwrap()
            .execute_batch(
                "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<2048)
             INSERT INTO meta(rowid,path,mtime_ns,size,indexed_ms)
             SELECT i, printf('/synthetic/%d.txt', i), 1, 16, 1 FROM n;
             INSERT INTO body(rowid,path,text) SELECT rowid,path,'ordinary report' FROM meta;",
            )
            .unwrap();
        let fired = Arc::new(AtomicBool::new(false));
        let progress_fired = fired.clone();
        let before_steps = Cell::new(0);
        let matches = store
            .match_ids_ordered(
                &Index::new(),
                &[b"report"],
                true,
                1,
                |_| true,
                || {
                    let cancelled = fired.load(Ordering::Acquire);
                    if !cancelled {
                        before_steps.set(before_steps.get() + 1);
                    }
                    cancelled
                },
                true,
                Some(Box::new(move || {
                    progress_fired.store(true, Ordering::Release);
                    true
                })),
            )
            .unwrap();
        assert!(fired.load(Ordering::Acquire));
        assert_eq!(
            before_steps.get(),
            1,
            "no second row fetch before SQLite interrupted"
        );
        assert!(matches.is_empty());
        assert_eq!(ranked_match_ok(&store, "report").unwrap(), 2048);
    }

    /// The churn race (lifecycle-matrix concurrent-edits): an older writer
    /// inserted a second document over a live rowid; deleting the row left
    /// the first postings behind, and ranked MATCH then failed "malformed".
    /// `orphan_postings` finds such a store.
    #[test]
    fn duplicate_rowid_inserts_leave_orphans_that_the_check_finds() {
        let store = Store::open(None, false, 0).unwrap();
        assert_eq!(store.orphan_postings().unwrap(), 0);
        {
            let c = store.conn.lock().unwrap();
            let mut next = 1i64;
            for round in 0..40i64 {
                c.execute_batch("BEGIN;").unwrap();
                for _ in 0..30 {
                    c.execute("INSERT INTO meta(rowid,path,mtime_ns,size,indexed_ms) VALUES (?1,'/r/'||?1,1,1,1)",[next]).unwrap();
                    c.execute(
                        "INSERT INTO body(rowid, path, text) VALUES (?1, 'p', 'churn text')",
                        params![next],
                    )
                    .unwrap();
                    next += 1;
                }
                // The old bug: a later batch inserts over a live rowid.
                if round >= 5 {
                    c.execute(
                        "INSERT INTO body(rowid, path, text) VALUES (?1, 'p', 'churn again')",
                        params![(round - 5) * 30 + 3],
                    )
                    .unwrap();
                }
                c.execute_batch("COMMIT;").unwrap();
            }
            for round in 5..40i64 {
                c.execute(
                    "DELETE FROM body WHERE rowid = ?1",
                    params![(round - 5) * 30 + 3],
                )
                .unwrap();
                c.execute("DELETE FROM meta WHERE rowid=?1", [(round - 5) * 30 + 3])
                    .unwrap();
            }
        }
        let orphan_count = store.orphan_postings().unwrap();
        let error = ranked_match_ok(&store, "text").unwrap_err();
        assert!(crate::health::is_corruption(&error));
        let unranked: i64 = store
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT count(*) FROM body WHERE body MATCH 'text'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        eprintln!(
            "bundled SQLite {}: {orphan_count} orphan IDs, ranked error {error}, unranked rows {unranked}",
            rusqlite::version()
        );
        assert!(orphan_count > 0 && unranked > orphan_count as i64);
        assert_eq!(store.repair_orphan_postings(|| {}).unwrap(), orphan_count);
        assert_eq!(store.orphan_postings().unwrap(), 0);
        assert_eq!(ranked_match_ok(&store, "text").unwrap(), 1165);
        assert_eq!(ranked_match_ok(&store, "ftsrepair").unwrap(), 0);
        store
            .conn
            .lock()
            .unwrap()
            .execute_batch("INSERT INTO body(body) VALUES('integrity-check')")
            .unwrap();
    }

    #[test]
    fn repairing_legacy_live_origins_prevents_obsolete_matches_and_future_orphans() {
        // All 45 overwritten rows still have valid indexed metadata and a
        // size row. Missing-size-only checks and FTS5 integrity-check both pass.
        for (old, new, expected) in [
            ("ghostline previousbody", "updatedown", 45),
            (
                "a heavily overlapping row alpha",
                "a heavily overlapping row bravo",
                45,
            ),
            ("identical words", "identical words", 0),
        ] {
            let dir = tempfile::tempdir().unwrap();
            {
                let store = Store::open(Some(dir.path()), true, 0).unwrap();
                let c = store.conn.lock().unwrap();
                for batch in 0..50 {
                    let tx = c.unchecked_transaction().unwrap();
                    for k in 1..=30 {
                        let id = batch * 30 + k;
                        tx.execute(
                            "INSERT INTO meta(rowid,path,mtime_ns,size,indexed_ms)
                                    VALUES (?1,'/fixture/'||?1,1,1,1)",
                            [id],
                        )
                        .unwrap();
                        tx.execute(
                            "INSERT INTO body(rowid,text) VALUES (?1,?2)",
                            params![id, old],
                        )
                        .unwrap();
                    }
                    if batch >= 5 {
                        tx.execute(
                            "INSERT INTO body(rowid,text) VALUES (?1,?2)",
                            params![(batch - 5) * 30 + 3, new],
                        )
                        .unwrap();
                    }
                    tx.commit().unwrap();
                }
            }
            let store = Store::open(Some(dir.path()), true, 0).unwrap();
            assert_eq!(store.orphan_postings().unwrap(), 0);
            store
                .conn
                .lock()
                .unwrap()
                .execute_batch("INSERT INTO body(body) VALUES('integrity-check')")
                .unwrap();
            assert_eq!(store.repair_orphan_postings(|| {}).unwrap(), expected);
            assert_eq!(store.file_count(), 1500 - expected as u32);
            for id in (3..45 * 30 + 3).step_by(30) {
                store
                    .put_body(
                        format!("/fixture/{id}").as_bytes(),
                        2,
                        10,
                        0,
                        b"cleanfresh",
                        None,
                    )
                    .unwrap();
            }
            assert_eq!(ranked_match_ok(&store, old).unwrap(), 1455);
            assert_eq!(ranked_match_ok(&store, "cleanfresh").unwrap(), 45);
            for id in (3..45 * 30 + 3).step_by(30) {
                store
                    .forget_path(format!("/fixture/{id}").as_bytes(), None)
                    .unwrap();
            }
            assert_eq!(store.orphan_postings().unwrap(), 0);
            assert_eq!(ranked_match_ok(&store, old).unwrap(), 1455);
            assert_eq!(
                store
                    .repair_orphan_postings(|| panic!("already clean"))
                    .unwrap(),
                0
            );
        }
    }

    #[test]
    fn writer_reusing_a_live_fts_rowid_respects_the_fts_entry() {
        // A metadata gap in an upgraded store is invisible to an orphan
        // scan: docsize still describes the old FTS entry. SQLite may next
        // assign its rowid to a new meta path.
        let store = Store::open(None, false, 0).unwrap();
        for round in 0..40 {
            let conn = store.conn.lock().unwrap();
            let tx = conn.unchecked_transaction().unwrap();
            for k in 1..=30 {
                let id = round * 30 + k;
                tx.execute("INSERT INTO body(rowid, text) VALUES(?1, 'obsolete')", [id])
                    .unwrap();
            }
            tx.commit().unwrap();
        }
        assert_eq!(store.orphan_postings().unwrap(), 0);
        for i in 0..1200 {
            store
                .put_body(
                    format!("/fixture/{i}.txt").as_bytes(),
                    1,
                    10,
                    0,
                    b"current",
                    None,
                )
                .unwrap();
        }
        let stale = ranked_match_ok(&store, "obsolete").unwrap();
        store.forget_path(b"/fixture", None).unwrap();
        assert_eq!(store.orphan_postings().unwrap(), 0);
        assert_eq!(ranked_match_ok(&store, "current").unwrap(), 0);
        assert_eq!(stale, 0);
    }

    #[test]
    fn schema_reset_cannot_keep_or_prematurely_remove_a_posting_certificate() {
        let store = Store::open(None, false, 0).unwrap();
        store
            .put_body(b"/fixture", 1, 7, 0, b"fixture", None)
            .unwrap();
        store
            .repair_orphan_postings(|| panic!("clean fixture"))
            .unwrap();
        let c = store.conn.lock().unwrap();
        c.execute_batch(
            "PRAGMA user_version=0;
            CREATE TRIGGER prevent_reset BEFORE DELETE ON state
            BEGIN SELECT RAISE(ABORT,'injected interruption'); END;",
        )
        .unwrap();
        assert!(Store::init_schema(&c).is_err());
        assert!(Store::has_current_audit(&c).unwrap());
        assert_eq!(
            c.query_row(
                "SELECT count(*) FROM body WHERE body MATCH 'fixture'",
                [],
                |r| r.get::<_, u32>(0)
            )
            .unwrap(),
            1
        );
        assert_eq!(
            c.query_row("PRAGMA user_version", [], |r| r.get::<_, u32>(0))
                .unwrap(),
            0
        );
        c.execute_batch("DROP TRIGGER prevent_reset").unwrap();
        Store::init_schema(&c).unwrap();
        assert!(!Store::has_current_audit(&c).unwrap());
    }

    #[test]
    fn repair_is_atomic_and_invalidates_only_the_affected_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(Some(dir.path()), true, 0).unwrap();
        {
            let c = store.conn.lock().unwrap();
            assert!(Store::state_value(&c, STATE_FTS_GUARD).is_none());
        }
        for (path, text) in [
            (&b"/r/victim"[..], &b"orphaned token"[..]),
            (b"/r/live", b"healthy token"),
            (b"/r/removed", b"excluded token"),
        ] {
            store
                .commit_batch(
                    &[],
                    &[PreparedBody {
                        path,
                        mtime_ns: 1,
                        size: text.len() as u64,
                        file_id: 0,
                        text,
                        existed: false,
                        extracted: Some((text, "{}")),
                    }],
                    None,
                    |_| {},
                )
                .unwrap();
        }
        store.forget_path(b"/r/removed", None).unwrap();
        store.conn.lock().unwrap().execute_batch(
            "DELETE FROM body_docsize WHERE id=(SELECT rowid FROM meta WHERE path='/r/victim');
             INSERT OR REPLACE INTO state VALUES('fts_rowid_guard','1');
             CREATE TRIGGER abort_repair BEFORE DELETE ON meta BEGIN SELECT RAISE(ABORT,'test fault'); END;"
        ).unwrap();
        assert_eq!(store.posting_repair_epoch(), 0);
        assert!(!store.posting_audit_current().unwrap());
        assert!(store.repair_orphan_postings(|| {}).is_err());
        assert!(
            !store.posting_audit_current().unwrap(),
            "failed repair cannot certify this store"
        );
        assert_eq!(store.posting_repair_epoch(), 0);
        assert_eq!(store.file_count(), 2);
        assert_eq!(store.orphan_postings().unwrap(), 1);
        assert_eq!(ranked_match_ok(&store, "ftsrepair").unwrap(), 0);
        store
            .conn
            .lock()
            .unwrap()
            .execute_batch("DROP TRIGGER abort_repair")
            .unwrap();
        let repaired = store
            .repair_orphan_postings(|| {
                // A persisted store's application connection can serve a healthy
                // term from the old WAL snapshot even while maintenance runs.
                assert_eq!(ranked_match_ok(&store, "healthy").unwrap(), 1);
            })
            .unwrap();
        assert_eq!(repaired, 1);
        assert_eq!(store.posting_repair_epoch(), 1);
        assert_eq!(store.file_count(), 1);
        assert_eq!(store.meta_paths_after(0).unwrap()[0].1, b"/r/live");
        for term in ["orphaned", "excluded", "ftsrepair"] {
            assert_eq!(ranked_match_ok(&store, term).unwrap(), 0);
        }
        assert_eq!(ranked_match_ok(&store, "healthy").unwrap(), 1);
        let saved: Vec<u8> = store
            .conn
            .lock()
            .unwrap()
            .query_row("SELECT text FROM extracted WHERE path='/r/live'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(saved, b"healthy token");
        assert_eq!(
            store
                .repair_orphan_postings(|| panic!("already repaired"))
                .unwrap(),
            0
        );
    }

    /// Stale `existed` hints (two updates of one path in a batch, or a hint
    /// the cache got wrong) never insert over a live rowid any more.
    #[test]
    fn stale_existed_hints_never_leave_orphan_postings() {
        let store = Store::open(None, false, 0).unwrap();
        let paths: Vec<Vec<u8>> = (0..400)
            .map(|i| format!("/r/churn{i:04}.txt").into_bytes())
            .collect();
        for round in 0..30usize {
            let mut bodies = Vec::new();
            for path in paths.iter().skip(round * 10).take(30) {
                for text in [&b"churn first"[..], b"churn second"] {
                    bodies.push(PreparedBody {
                        path,
                        mtime_ns: round as i64,
                        size: 11,
                        file_id: 0,
                        text,
                        existed: false, // deliberately stale for repeats
                        extracted: None,
                    });
                }
            }
            store.commit_batch(&[], &bodies, None, |_| {}).unwrap();
        }
        let forgets: Vec<&[u8]> = paths.iter().step_by(2).map(Vec::as_slice).collect();
        store.commit_batch(&forgets, &[], None, |_| {}).unwrap();
        assert_eq!(store.orphan_postings().unwrap(), 0);
        let live = paths
            .iter()
            .skip(1)
            .step_by(2)
            .take_while(|p| p.as_slice() < b"/r/churn0320")
            .count();
        assert_eq!(ranked_match_ok(&store, "churn").unwrap(), live);
        assert_eq!(store.file_count() as usize, live);
    }

    #[test]
    fn coverage_state_round_trips_and_older_databases_read_as_unknown() {
        let dir = tempfile::tempdir().unwrap();
        {
            let store = Store::open(Some(dir.path()), true, 0).unwrap();
            assert_eq!(
                store.coverage(),
                Some(Coverage::Partial),
                "new store is partial"
            );
            store
                .put_body(b"/r/a.txt", 1, 1, 0, b"alpha", None)
                .unwrap();
            store.set_coverage(Coverage::Complete).unwrap();
            assert_eq!(store.coverage_generation(), 0);
            store.set_coverage(Coverage::Partial).unwrap();
            assert_eq!(store.coverage_generation(), 1);
        }
        let ro = Store::open_read_only(dir.path()).unwrap();
        assert_eq!(ro.coverage(), Some(Coverage::Partial));
        drop(ro);
        // A database written before the state table existed: no coverage
        // row (callers treat it as complete) and an orphan check is due.
        let db = dir.path().join("index").join(DB_NAME);
        {
            let c = Connection::open(&db).unwrap();
            c.execute_batch("DROP TABLE state;").unwrap();
        }
        let ro = Store::open_read_only(dir.path()).unwrap();
        assert_eq!(ro.coverage(), None);
        drop(ro);
        let store = Store::open(Some(dir.path()), true, 0).unwrap();
        assert_eq!(
            store.coverage(),
            None,
            "bodies present: not assumed partial"
        );
        assert_eq!(store.orphan_postings().unwrap(), 0);
        assert_eq!(
            store.repair_orphan_postings(|| panic!("healthy")).unwrap(),
            0
        );
    }

    #[test]
    fn batch_metadata_round_trips_non_utf8_paths() {
        let dir = tempfile::tempdir().unwrap();
        let path = b"/root/nonutf8-\xff.txt";
        {
            let store = Store::open(Some(dir.path()), true, 0).unwrap();
            store
                .put_body(path, 17, 23, 0, b"searchable body", None)
                .unwrap();
            assert_eq!(store.meta_paths_after(0).unwrap()[0].1, path);
        }
        let store = Store::open(Some(dir.path()), true, 0).unwrap();
        assert_eq!(store.file_count(), 1);
        assert_eq!(
            store.known.lock().unwrap().get(&path_hash(path)),
            Some(&KnownMeta {
                mtime_ns: 17,
                size: 23
            }),
        );
        store.forget_path(path, None).unwrap();
        assert_eq!(store.file_count(), 0);
    }
}
