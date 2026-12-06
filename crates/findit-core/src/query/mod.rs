//! Query grammar parser (`engine/src/query.zig`, `docs/QUERY.md`).

pub mod regex;

use crate::score::MAX_NEEDLE;
use crate::text::fold;

pub const MAX_ATOMS: usize = 8;
pub const MAX_FILTERS: usize = 16;
/// OR branches. One branch is the ordinary all-atoms-AND query.
pub const MAX_GROUPS: usize = 8;
pub const ATOM_CAP: usize = 64;
pub const RAW_CAP: usize = 1024;
pub const MAX_EXT: usize = 8;
pub const ACRONYM_MIN: usize = 2;
pub const ACRONYM_MAX: usize = 6;
pub const MAX_TAG_TERMS: usize = 8;
pub const MAX_TAG_NAME_LEN: usize = 64;

const NS_PER_S: i64 = 1_000_000_000;
const DAY_S: i64 = 86_400;

/// Slice descriptor into `Query::buf` so `Query` is self-contained without self-referential borrows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BufSlice {
    pub off: u16,
    pub len: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Atom {
    pub text: BufSlice,
    pub raw_off: u32,
    pub exact: bool,
    pub acronym_ok: bool,
}

/// One OR branch: a contiguous range of positive and negated atoms that must
/// all match (negations must not). Filters are not stored here: they apply to
/// the whole query, so `ext:pdf a OR b` means `ext:pdf AND (a OR b)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Group {
    pub atom_start: u16,
    pub atom_len: u16,
    pub neg_start: u16,
    pub neg_len: u16,
    pub needle_off: u16,
    pub needle_len: u16,
}

/// Parser-local AND clause. Folded atom slices point into `Query::buf`, so a
/// clause can be copied into another without re-folding the text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Clause {
    pos: [Atom; MAX_ATOMS],
    n_pos: usize,
    neg: [Atom; MAX_ATOMS],
    n_neg: usize,
}

impl Clause {
    fn merge(&self, other: &Clause) -> Option<Clause> {
        if self.n_pos + other.n_pos > MAX_ATOMS || self.n_neg + other.n_neg > MAX_ATOMS {
            return None;
        }
        let mut out = Clause::default();
        out.pos[..self.n_pos].copy_from_slice(&self.pos[..self.n_pos]);
        out.pos[self.n_pos..self.n_pos + other.n_pos].copy_from_slice(&other.pos[..other.n_pos]);
        out.n_pos = self.n_pos + other.n_pos;
        out.neg[..self.n_neg].copy_from_slice(&self.neg[..self.n_neg]);
        out.neg[self.n_neg..self.n_neg + other.n_neg].copy_from_slice(&other.neg[..other.n_neg]);
        out.n_neg = self.n_neg + other.n_neg;
        Some(out)
    }
}

/// `OR` (standalone, case-insensitive) or parentheses outside a quoted term.
/// A bare `or` and a filename containing parentheses stay ordinary atoms.
fn has_boolean_syntax(raw: &[u8]) -> bool {
    let mut i = 0;
    let mut quoted = false;
    let mut saw_content = false;
    let mut saw_group = false;
    let mut depth = 0usize;
    while i < raw.len() {
        let b = raw[i];
        if b == b'"' {
            quoted = !quoted;
            saw_content = true;
            i += 1;
            continue;
        }
        if quoted {
            i += 1;
            continue;
        }
        // Grouping parentheses are standalone tokens. A parenthesis inside a
        // regex value (`re:(?i)invoice`) belongs to the filter, not the grammar.
        let bang_starts_term =
            i > 0 && raw[i - 1] == b'!' && (i < 2 || is_ws(raw[i - 2]) || raw[i - 2] == b'(');
        if b == b'(' && (i == 0 || is_ws(raw[i - 1]) || raw[i - 1] == b')' || bang_starts_term) {
            depth += 1;
            saw_group = true;
            saw_content = true;
            i += 1;
            continue;
        }
        if b == b')' && depth > 0 && (i + 1 == raw.len() || is_ws(raw[i + 1]) || raw[i + 1] == b')')
        {
            depth -= 1;
            i += 1;
            continue;
        }
        if (b == b'o' || b == b'O')
            && i + 2 <= raw.len()
            && raw[i..i + 2].eq_ignore_ascii_case(b"or")
        {
            let before_ok = i == 0 || is_ws(raw[i - 1]) || raw[i - 1] == b'(';
            let after = i + 2;
            let after_ok = after == raw.len() || is_ws(raw[after]) || raw[after] == b')';
            if before_ok && after_ok && saw_content {
                return true;
            }
        }
        if !is_ws(b) {
            saw_content = true;
        }
        i += 1;
    }
    saw_group
}

/// Inclusive range; `None` = unbounded. Bytes for `size:`, ns for `dm:`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Range {
    pub min: Option<i64>,
    pub max: Option<i64>,
}

impl Range {
    #[inline]
    pub fn contains(&self, v: i64) -> bool {
        if let Some(m) = self.min
            && v < m
        {
            return false;
        }
        if let Some(m) = self.max
            && v > m
        {
            return false;
        }
        true
    }
}

/// M2-047 `origin:` values. Evaluated against recorded macOS metadata only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OriginFilter {
    /// No usable recorded URL host (attribute missing, unreadable, or no host).
    Unknown,
    /// More than one distinct recorded host.
    Ambiguous,
    /// At least one recorded URL host.
    Known,
    /// A `com.apple.quarantine` attribute is present.
    Quarantined,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IsFlag {
    Hidden,
    Cloud,
    Local,
    Offline,
    Recent,
}

impl IsFlag {
    pub const fn as_str(self) -> &'static str {
        match self {
            IsFlag::Hidden => "hidden",
            IsFlag::Cloud => "cloud",
            IsFlag::Local => "local",
            IsFlag::Offline => "offline",
            IsFlag::Recent => "recent",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KindFilter {
    File,
    Dir,
    Package,
    Symlink,
}

impl KindFilter {
    pub const fn as_str(self) -> &'static str {
        match self {
            KindFilter::File => "file",
            KindFilter::Dir => "dir",
            KindFilter::Package => "package",
            KindFilter::Symlink => "symlink",
        }
    }
}

pub const TYPE_IMAGE: u8 = 1 << 0;
pub const TYPE_VIDEO: u8 = 1 << 1;
pub const TYPE_AUDIO: u8 = 1 << 2;
pub const TYPE_DOC: u8 = 1 << 3;
pub const TYPE_ARCHIVE: u8 = 1 << 4;
pub const TYPE_APP: u8 = 1 << 5;
pub const TYPE_WEB: u8 = 1 << 6;

pub struct TypeGroup {
    pub bit: u8,
    pub name: &'static [u8],
    pub exts: &'static [&'static [u8]],
}

const IMAGE_EXTS: &[&[u8]] = &[
    b"jpg", b"jpeg", b"png", b"gif", b"heic", b"heif", b"webp", b"tiff", b"tif", b"bmp", b"raw",
    b"dng", b"svg", b"ico",
];
const VIDEO_EXTS: &[&[u8]] = &[
    b"mov", b"mp4", b"m4v", b"avi", b"mkv", b"mpg", b"mpeg", b"webm", b"3gp",
];
const AUDIO_EXTS: &[&[u8]] = &[
    b"mp3", b"m4a", b"aac", b"wav", b"aiff", b"aif", b"flac", b"caf", b"ogg",
];
const DOC_EXTS: &[&[u8]] = &[
    b"pdf", b"txt", b"rtf", b"md", b"csv", b"tsv", b"doc", b"docx", b"xls", b"xlsx", b"ppt",
    b"pptx", b"pages", b"numbers", b"key", b"odt", b"ods", b"odp", b"epub",
];
const ARCHIVE_EXTS: &[&[u8]] = &[b"zip", b"dmg", b"iso", b"7z", b"rar", b"tar", b"gz"];
const APP_EXTS: &[&[u8]] = &[b"app", b"pkg"];
const WEB_EXTS: &[&[u8]] = &[b"html", b"htm", b"css", b"js", b"json", b"xml", b"plist"];

pub const TYPE_GROUPS: &[TypeGroup] = &[
    TypeGroup {
        bit: TYPE_IMAGE,
        name: b"image",
        exts: IMAGE_EXTS,
    },
    TypeGroup {
        bit: TYPE_VIDEO,
        name: b"video",
        exts: VIDEO_EXTS,
    },
    TypeGroup {
        bit: TYPE_AUDIO,
        name: b"audio",
        exts: AUDIO_EXTS,
    },
    TypeGroup {
        bit: TYPE_DOC,
        name: b"doc",
        exts: DOC_EXTS,
    },
    TypeGroup {
        bit: TYPE_ARCHIVE,
        name: b"archive",
        exts: ARCHIVE_EXTS,
    },
    TypeGroup {
        bit: TYPE_APP,
        name: b"app",
        exts: APP_EXTS,
    },
    TypeGroup {
        bit: TYPE_WEB,
        name: b"web",
        exts: WEB_EXTS,
    },
];

pub fn type_bit(name: &[u8]) -> Option<u8> {
    for g in TYPE_GROUPS {
        if g.name == name {
            return Some(g.bit);
        }
    }
    None
}

pub fn ext_in_type(bits: u8, ext_folded: &[u8]) -> bool {
    if bits == 0 || ext_folded.is_empty() {
        return false;
    }
    for g in TYPE_GROUPS {
        if (bits & g.bit) == 0 {
            continue;
        }
        if g.exts.contains(&ext_folded) {
            return true;
        }
    }
    false
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ExtList {
    pub items: [BufSlice; MAX_EXT],
    pub n: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GlobTerm {
    pub pattern: BufSlice,
    pub anchored: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RegexTerm {
    pub pattern: BufSlice,
    pub on_path: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TagList {
    pub items: [BufSlice; MAX_TAG_TERMS],
    pub n: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ContentTerm {
    pub text: BufSlice,
    pub phrase: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterKind {
    Ext(ExtList),
    Size(Range),
    Dm(Range),
    Path(BufSlice),
    In(BufSlice),
    Kind(KindFilter),
    Is(IsFlag),
    Content(ContentTerm),
    Repo(BufSlice),
    On(BufSlice),
    Glob(GlobTerm),
    Re(RegexTerm),
    Tag(TagList),
    Sem(BufSlice),
    Types(u8),
    Name(BufSlice),
    Sort(BufSlice),
    /// `from:example.com`: a recorded download-origin host (M2-047).
    From(BufSlice),
    Origin(OriginFilter),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Filter {
    pub neg: bool,
    pub raw_off: u32,
    pub kind: FilterKind,
}

/// The raw term at `filter_error` (byte offset + 1): up to the next whitespace
/// outside double quotes. Empty when out of range.
pub fn error_term(raw: &[u8], filter_error: u32) -> &[u8] {
    if filter_error == 0 || (filter_error as usize) > raw.len() {
        return b"";
    }
    let start = (filter_error as usize) - 1;
    let mut i = start;
    let mut quoted = false;
    while i < raw.len() {
        let b = raw[i];
        if b == b'"' {
            quoted = !quoted;
        }
        if !quoted && (b == b' ' || b == b'\t' || b == b'\n') {
            break;
        }
        i += 1;
    }
    &raw[start..i]
}

pub struct Query {
    pub buf: [u8; RAW_CAP * 4],
    pub used: usize,
    pub atoms: [Atom; MAX_ATOMS],
    pub n: usize,
    pub neg: [Atom; MAX_ATOMS],
    pub n_neg: usize,
    pub filters: [Filter; MAX_FILTERS],
    pub n_filters: usize,
    pub filter_error: u32,
    pub needle_buf: [u8; MAX_NEEDLE],
    pub needle_len: usize,
    pub has_multi: bool,
    /// Empty for a filters-only query. Exactly one group when the query has no
    /// `OR`; more than one when it does. The legacy single-group accessors keep
    /// the common path unchanged.
    pub groups: [Group; MAX_GROUPS],
    pub n_groups: usize,
    pub boolean: bool,
}

impl Default for Query {
    fn default() -> Self {
        Self {
            buf: [0; RAW_CAP * 4],
            used: 0,
            atoms: [Atom::default(); MAX_ATOMS],
            n: 0,
            neg: [Atom::default(); MAX_ATOMS],
            n_neg: 0,
            filters: [Filter {
                neg: false,
                raw_off: 0,
                kind: FilterKind::Types(0),
            }; MAX_FILTERS],
            n_filters: 0,
            filter_error: 0,
            needle_buf: [0; MAX_NEEDLE],
            needle_len: 0,
            has_multi: false,
            groups: [Group::default(); MAX_GROUPS],
            n_groups: 0,
            boolean: false,
        }
    }
}

impl Query {
    #[inline]
    pub fn slice(&self, s: BufSlice) -> &[u8] {
        let start = s.off as usize;
        let end = start + (s.len as usize);
        &self.buf[start..end]
    }

    #[inline]
    pub fn atom_text(&self, a: &Atom) -> &[u8] {
        self.slice(a.text)
    }

    #[inline]
    pub fn positive_iter(&self) -> &[Atom] {
        &self.atoms[..self.n]
    }

    #[inline]
    pub fn negated_iter(&self) -> &[Atom] {
        &self.neg[..self.n_neg]
    }

    #[inline]
    pub fn filter_list(&self) -> &[Filter] {
        &self.filters[..self.n_filters]
    }

    #[inline]
    pub fn groups(&self) -> &[Group] {
        &self.groups[..self.n_groups]
    }

    #[inline]
    pub fn group_atoms(&self, group: &Group) -> &[Atom] {
        let start = group.atom_start as usize;
        &self.atoms[start..start + group.atom_len as usize]
    }

    #[inline]
    pub fn group_negated(&self, group: &Group) -> &[Atom] {
        let start = group.neg_start as usize;
        &self.neg[start..start + group.neg_len as usize]
    }

    #[inline]
    pub fn group_needle(&self, group: &Group) -> &[u8] {
        let start = group.needle_off as usize;
        &self.needle_buf[start..start + group.needle_len as usize]
    }

    /// True when the query has more than one OR branch and the group-aware
    /// search path must run.
    #[inline]
    pub fn is_or(&self) -> bool {
        self.n_groups > 1
    }

    #[inline]
    pub fn needle(&self) -> &[u8] {
        &self.needle_buf[..self.needle_len]
    }

    #[inline]
    pub fn has_acronym_atom(&self) -> bool {
        self.positive_iter().iter().any(|a| a.acronym_ok)
    }

    #[inline]
    pub fn filters_only(&self) -> bool {
        self.n == 0 && (self.n_filters > 0 || self.n_neg > 0)
    }

    #[inline]
    pub fn set_error(&mut self, raw_off: usize) {
        if self.filter_error == 0 {
            self.filter_error = (raw_off + 1) as u32;
        }
    }

    pub fn positive_terms_excluding(&self, raw_off: u32) -> usize {
        let mut n = self.n;
        for f in self.filter_list() {
            if !f.neg && f.raw_off != raw_off {
                n += 1;
            }
        }
        n
    }

    fn fold_into(&mut self, s: &[u8]) -> BufSlice {
        let start = self.used;
        let out_len = fold::fold(&mut self.buf[start..], s).len();
        self.used += out_len;
        BufSlice {
            off: start as u16,
            len: out_len as u16,
        }
    }

    fn fold_ascii_into(&mut self, s: &[u8]) -> BufSlice {
        let start = self.used;
        let room = self.buf.len() - start;
        let n = s.len().min(room);
        for (i, &b) in s[..n].iter().enumerate() {
            self.buf[start + i] = b.to_ascii_lowercase();
        }
        self.used += n;
        BufSlice {
            off: start as u16,
            len: n as u16,
        }
    }

    fn copy_into(&mut self, s: &[u8]) -> BufSlice {
        let start = self.used;
        let room = self.buf.len() - start;
        let n = s.len().min(room);
        self.buf[start..start + n].copy_from_slice(&s[..n]);
        self.used += n;
        BufSlice {
            off: start as u16,
            len: n as u16,
        }
    }

    /// Parses `raw_in` with one fixed local UTC offset (seconds), resolved
    /// lazily and at most once, only for `dm:`. Kept for callers and golden
    /// vectors that pin an offset; the engine uses [`Query::parse_zoned`] so
    /// historical dates get the offset that applied on that date (L-11).
    pub fn parse(&mut self, raw_in: &[u8], now_ns: i64, gmtoff_s: &mut dyn FnMut() -> i64) {
        let mut fixed = None;
        self.parse_zoned(raw_in, now_ns, &mut |_| {
            *fixed.get_or_insert_with(&mut *gmtoff_s)
        });
    }

    /// Parses `raw_in`. `offset_at(t)` returns the local UTC offset (seconds,
    /// `tm_gmtoff`) in effect at the UTC instant `t` (seconds); it is called
    /// only for `dm:` filters, so non-date queries never consult the timezone.
    /// Calendar-day bounds are computed with the offset of each boundary, so a
    /// date in the other DST season (or a 23/25-hour transition day) is exact.
    pub fn parse_zoned(
        &mut self,
        raw_in: &[u8],
        now_ns: i64,
        offset_at: &mut dyn FnMut(i64) -> i64,
    ) {
        self.n_groups = 0;
        self.boolean = false;
        self.groups = [Group::default(); MAX_GROUPS];
        let raw = &raw_in[..raw_in.len().min(RAW_CAP)];
        // Boolean grammar is for typed text. A query with invalid UTF-8 is
        // kept on the legacy byte parser so fuzzed/binary input cannot silently
        // change meaning because a stray '(' looked like grouping.
        if std::str::from_utf8(raw).is_ok() && has_boolean_syntax(raw) {
            self.boolean = true;
            self.parse_boolean(raw, now_ns, offset_at);
            return;
        }
        self.parse_plain(raw, now_ns, offset_at);
    }

    fn parse_plain(&mut self, raw: &[u8], now_ns: i64, local_offset: &mut dyn FnMut(i64) -> i64) {
        let mut i = 0;
        while i < raw.len() {
            while i < raw.len() && is_ws(raw[i]) {
                i += 1;
            }
            if i >= raw.len() {
                break;
            }
            let term_start = i;
            let mut neg = false;
            if raw[i] == b'!' && i + 1 < raw.len() && !is_ws(raw[i + 1]) {
                neg = true;
                i += 1;
            }
            if raw[i] == b'"' {
                let q0 = i + 1;
                let mut q1 = q0;
                while q1 < raw.len() && raw[q1] != b'"' {
                    q1 += 1;
                }
                let inner = &raw[q0..q1];
                i = if q1 < raw.len() { q1 + 1 } else { q1 };
                if !inner.is_empty() {
                    self.add_atom(inner, term_start, neg, true);
                }
                continue;
            }
            let mut j = i;
            while j < raw.len() && !is_ws(raw[j]) {
                j += 1;
            }
            if let Some(qc) = raw[i..j].windows(2).position(|w| w == b":\"") {
                let open = i + qc + 2;
                if let Some(rel_close) = raw[open..].iter().position(|&b| b == b'"') {
                    let close = open + rel_close;
                    if close >= j {
                        j = close + 1;
                    }
                } else {
                    j = raw.len();
                }
            }
            let mut term = &raw[i..j];
            if is_sem_term(term) {
                let key_end = term.iter().position(|&b| b == b':').unwrap();
                if key_end + 1 >= term.len() || term[key_end + 1] != b'"' {
                    let mut end = j;
                    while end < raw.len() {
                        while end < raw.len() && is_ws(raw[end]) {
                            end += 1;
                        }
                        if end >= raw.len() {
                            break;
                        }
                        let mut k = end;
                        while k < raw.len() && !is_ws(raw[k]) {
                            k += 1;
                        }
                        if is_filter_token(&raw[end..k]) {
                            break;
                        }
                        end = k;
                    }
                    term = &raw[i..end];
                    j = end;
                }
            }
            i = j;
            if let Some(colon) = term.iter().position(|&b| b == b':') {
                let key = &term[..colon];
                let value = &term[colon + 1..];
                if let Some(handled) =
                    self.parse_filter(key, value, term_start, neg, now_ns, local_offset)
                {
                    if !handled {
                        self.set_error(term_start);
                    }
                    continue;
                }
            }
            if term.is_empty() {
                continue;
            }
            self.add_atom(term, term_start, neg, false);
        }
        self.build_needle();
        if self.n > 0 {
            self.groups[0] = Group {
                atom_start: 0,
                atom_len: self.n as u16,
                neg_start: 0,
                neg_len: self.n_neg as u16,
                needle_off: 0,
                needle_len: self.needle_len as u16,
            };
            self.n_groups = 1;
        }
    }

    /// Boolean expression: `OR` is lower precedence than the implicit AND, and
    /// parentheses override both. Filters apply to the whole query and are
    /// hoisted out of the branches. The parser flattens the expression into at
    /// most `MAX_GROUPS` AND clauses (disjunctive normal form) so search can
    /// evaluate one branch per row without a second AST walk.
    fn parse_boolean(&mut self, raw: &[u8], now_ns: i64, local_offset: &mut dyn FnMut(i64) -> i64) {
        let mut cursor = 0usize;
        let clauses = self.parse_or(raw, &mut cursor, now_ns, local_offset);
        while cursor < raw.len() && is_ws(raw[cursor]) {
            cursor += 1;
        }
        if cursor < raw.len() {
            self.set_error_bounded(raw, cursor);
        }
        self.commit_clauses(&clauses);
    }

    /// Engine offsets are one-based, so an error at EOF must point at the last
    /// byte rather than one past it (the fuzz invariant is `offset <= len`).
    fn set_error_bounded(&mut self, raw: &[u8], cursor: usize) {
        if raw.is_empty() {
            return;
        }
        self.set_error(cursor.min(raw.len() - 1));
    }

    fn skip_ws(raw: &[u8], cursor: &mut usize) {
        while *cursor < raw.len() && is_ws(raw[*cursor]) {
            *cursor += 1;
        }
    }

    /// `OR` as a standalone, case-insensitive token. A filename `or` that is
    /// followed by more text is still an ordinary atom; only the exact token
    /// separates branches.
    fn at_or(raw: &[u8], cursor: usize) -> bool {
        if cursor + 2 > raw.len() || !raw[cursor..cursor + 2].eq_ignore_ascii_case(b"or") {
            return false;
        }
        let before_ok = cursor == 0 || is_ws(raw[cursor - 1]) || raw[cursor - 1] == b'(';
        let after = cursor + 2;
        let after_ok = after == raw.len() || is_ws(raw[after]) || raw[after] == b')';
        before_ok && after_ok
    }

    fn parse_or(
        &mut self,
        raw: &[u8],
        cursor: &mut usize,
        now_ns: i64,
        local_offset: &mut dyn FnMut(i64) -> i64,
    ) -> Vec<Clause> {
        let mut out = self.parse_and(raw, cursor, now_ns, local_offset);
        loop {
            Self::skip_ws(raw, cursor);
            if !Self::at_or(raw, *cursor) {
                break;
            }
            *cursor += 2;
            let rhs = self.parse_and(raw, cursor, now_ns, local_offset);
            if rhs.iter().all(|c| c.n_pos == 0 && c.n_neg == 0) {
                // `ext:pdf OR` (and `report OR`) leave an empty branch. Without
                // this, a filter-only left side produced no positive clause and
                // the dangling OR fell through as a plain filter scan.
                self.set_error_bounded(raw, *cursor);
                break;
            }
            out.extend(rhs);
            if out.len() > MAX_GROUPS {
                self.set_error_bounded(raw, *cursor);
                out.truncate(MAX_GROUPS);
                break;
            }
        }
        out
    }

    fn parse_and(
        &mut self,
        raw: &[u8],
        cursor: &mut usize,
        now_ns: i64,
        local_offset: &mut dyn FnMut(i64) -> i64,
    ) -> Vec<Clause> {
        let mut out = vec![Clause::default()];
        loop {
            Self::skip_ws(raw, cursor);
            if *cursor >= raw.len() || raw[*cursor] == b')' || Self::at_or(raw, *cursor) {
                break;
            }
            let operand = if raw[*cursor] == b'(' {
                *cursor += 1;
                let inner = self.parse_or(raw, cursor, now_ns, local_offset);
                Self::skip_ws(raw, cursor);
                if *cursor < raw.len() && raw[*cursor] == b')' {
                    *cursor += 1;
                } else {
                    self.set_error_bounded(raw, *cursor);
                }
                inner
            } else if raw[*cursor] == b'!' && raw.get(*cursor + 1) == Some(&b'(') {
                // De Morgan would change the shape of the expression; refuse
                // visibly instead of silently negating only the first term.
                self.set_error(*cursor);
                *cursor += 2;
                let _ = self.parse_or(raw, cursor, now_ns, local_offset);
                Self::skip_ws(raw, cursor);
                if *cursor < raw.len() && raw[*cursor] == b')' {
                    *cursor += 1;
                }
                continue;
            } else {
                match self.parse_boolean_term(raw, cursor, now_ns, local_offset) {
                    Some(term) => vec![term],
                    None => continue,
                }
            };
            let mut combined = Vec::new();
            'outer: for left in &out {
                for right in &operand {
                    let Some(merged) = left.merge(right) else {
                        self.set_error_bounded(raw, *cursor);
                        break 'outer;
                    };
                    combined.push(merged);
                    if combined.len() > MAX_GROUPS {
                        self.set_error_bounded(raw, *cursor);
                        break 'outer;
                    }
                }
            }
            if combined.is_empty() {
                break;
            }
            out = combined;
        }
        out
    }

    /// One atom or filter. A filter is parsed globally and contributes no
    /// clause; an atom becomes a one-term clause.
    fn parse_boolean_term(
        &mut self,
        raw: &[u8],
        cursor: &mut usize,
        now_ns: i64,
        local_offset: &mut dyn FnMut(i64) -> i64,
    ) -> Option<Clause> {
        let term_start = *cursor;
        let mut neg = false;
        if raw[*cursor] == b'!' && *cursor + 1 < raw.len() && !is_ws(raw[*cursor + 1]) {
            neg = true;
            *cursor += 1;
        }
        if *cursor < raw.len() && raw[*cursor] == b'"' {
            let q0 = *cursor + 1;
            let mut q1 = q0;
            while q1 < raw.len() && raw[q1] != b'"' {
                q1 += 1;
            }
            let inner = &raw[q0..q1];
            *cursor = if q1 < raw.len() { q1 + 1 } else { q1 };
            if inner.is_empty() {
                return None;
            }
            return self.atom_clause(inner, term_start, neg, true);
        }
        let value_start = *cursor;
        // A recognized regex filter owns its value boundaries: `re:(a|b)` is
        // one term, and the parentheses belong to the pattern, not to the
        // Boolean grammar. Other values keep the grammar's delimiters.
        let mut key_end = value_start;
        while key_end < raw.len()
            && raw[key_end] != b':'
            && !is_ws(raw[key_end])
            && raw[key_end] != b'('
            && raw[key_end] != b')'
        {
            key_end += 1;
        }
        let regex_filter =
            key_end < raw.len() && raw[key_end] == b':' && is_regex_key(&raw[value_start..key_end]);
        let mut j = if regex_filter {
            scan_regex_value(raw, key_end + 1)
        } else {
            scan_quoted_term(raw, value_start)
        };
        let mut term = &raw[value_start..j];
        if is_sem_term(term) {
            let key_end = term.iter().position(|&b| b == b':').unwrap();
            if key_end + 1 >= term.len() || term[key_end + 1] != b'"' {
                let mut end = j;
                while end < raw.len() {
                    while end < raw.len() && is_ws(raw[end]) {
                        end += 1;
                    }
                    if end >= raw.len()
                        || raw[end] == b'('
                        || raw[end] == b')'
                        || Self::at_or(raw, end)
                    {
                        break;
                    }
                    let mut k = end;
                    while k < raw.len() && !is_ws(raw[k]) && raw[k] != b'(' && raw[k] != b')' {
                        k += 1;
                    }
                    if is_filter_token(&raw[end..k]) {
                        break;
                    }
                    end = k;
                }
                term = &raw[value_start..end];
                j = end;
            }
        }
        *cursor = j;
        if let Some(colon) = term.iter().position(|&b| b == b':') {
            let key = &term[..colon];
            let value = &term[colon + 1..];
            if let Some(handled) =
                self.parse_filter(key, value, term_start, neg, now_ns, local_offset)
            {
                if !handled {
                    self.set_error(term_start);
                }
                return None;
            }
        }
        if term.is_empty() {
            return None;
        }
        self.atom_clause(term, term_start, neg, false)
    }

    fn atom_clause(
        &mut self,
        text: &[u8],
        raw_off: usize,
        neg: bool,
        exact: bool,
    ) -> Option<Clause> {
        let folded = self.fold_into(text);
        if folded.len == 0 {
            return None;
        }
        let atom = Atom {
            text: folded,
            raw_off: raw_off as u32,
            exact,
            acronym_ok: !exact && is_acronym_candidate(self.slice(folded)),
        };
        let mut clause = Clause::default();
        if neg {
            clause.neg[0] = atom;
            clause.n_neg = 1;
        } else {
            clause.pos[0] = atom;
            clause.n_pos = 1;
        }
        Some(clause)
    }

    fn commit_clauses(&mut self, clauses: &[Clause]) {
        // A lone filter branch would match everything; reject that shape rather
        // than quietly turning `ext:pdf OR invoice` into `ext:pdf`.
        if clauses.iter().any(|c| c.n_pos == 0) && clauses.iter().any(|c| c.n_pos > 0) {
            self.set_error(0);
        }
        // `()` and `( )` carry no term and no filter: an empty expression is a
        // visible error, not a recents list.
        if self.n_filters == 0 && clauses.iter().all(|c| c.n_pos == 0 && c.n_neg == 0) {
            self.set_error(0);
        }
        if clauses.len() > MAX_GROUPS {
            self.set_error(0);
        }
        // Commit once. Parsing can produce a clause carrying up to MAX_ATOMS
        // atoms, while the whole query shares MAX_ATOMS positive and MAX_ATOMS
        // negative slots. Validate the aggregate before copying anything so a
        // too-large DNF fails visibly instead of filling half an array.
        let mut total_pos = 0usize;
        let mut total_neg = 0usize;
        let mut written = 0usize;
        for clause in clauses.iter().take(MAX_GROUPS) {
            if clause.n_pos == 0 && clause.n_neg == 0 {
                continue;
            }
            if total_pos + clause.n_pos > MAX_ATOMS || total_neg + clause.n_neg > MAX_ATOMS {
                self.set_error(0);
                break;
            }
            let mut needle_need = clause.n_pos.saturating_sub(1);
            for atom in &clause.pos[..clause.n_pos] {
                needle_need += (atom.text.len as usize).min(ATOM_CAP);
            }
            if self.needle_len + needle_need > MAX_NEEDLE {
                self.set_error(0);
                break;
            }
            let atom_start = self.n;
            for atom in &clause.pos[..clause.n_pos] {
                self.atoms[self.n] = *atom;
                self.n += 1;
                if atom.text.len >= 2 {
                    self.has_multi = true;
                }
            }
            let neg_start = self.n_neg;
            for atom in &clause.neg[..clause.n_neg] {
                self.neg[self.n_neg] = *atom;
                self.n_neg += 1;
            }
            let needle_off = self.needle_len;
            for (i, atom) in clause.pos[..clause.n_pos].iter().enumerate() {
                if i > 0 {
                    self.needle_buf[self.needle_len] = b' ';
                    self.needle_len += 1;
                }
                let start = atom.text.off as usize;
                let cap = (atom.text.len as usize).min(ATOM_CAP);
                self.needle_buf[self.needle_len..self.needle_len + cap]
                    .copy_from_slice(&self.buf[start..start + cap]);
                self.needle_len += cap;
            }
            self.groups[written] = Group {
                atom_start: atom_start as u16,
                atom_len: (self.n - atom_start) as u16,
                neg_start: neg_start as u16,
                neg_len: (self.n_neg - neg_start) as u16,
                needle_off: needle_off as u16,
                needle_len: (self.needle_len - needle_off) as u16,
            };
            total_pos += clause.n_pos;
            total_neg += clause.n_neg;
            written += 1;
        }
        self.n_groups = written;
        if self.n_groups == 0 && self.n_filters > 0 {
            self.boolean = false;
        }
    }

    fn add_atom(&mut self, text: &[u8], raw_off: usize, neg: bool, exact: bool) {
        let folded = self.fold_into(text);
        if folded.len == 0 {
            return;
        }
        let acronym_ok = !exact && is_acronym_candidate(self.slice(folded));
        let atom = Atom {
            text: folded,
            raw_off: raw_off as u32,
            exact,
            acronym_ok,
        };
        if neg {
            if self.n_neg == MAX_ATOMS {
                return;
            }
            self.neg[self.n_neg] = atom;
            self.n_neg += 1;
        } else {
            if self.n == MAX_ATOMS {
                return;
            }
            self.atoms[self.n] = atom;
            self.n += 1;
            if folded.len >= 2 {
                self.has_multi = true;
            }
        }
    }

    fn parse_filter(
        &mut self,
        key: &[u8],
        value: &[u8],
        raw_off: usize,
        neg: bool,
        now_ns: i64,
        offset_at: &mut dyn FnMut(i64) -> i64,
    ) -> Option<bool> {
        let mut kbuf = [0u8; 16];
        if key.is_empty() || key.len() > kbuf.len() {
            return None;
        }
        for (idx, &b) in key.iter().enumerate() {
            kbuf[idx] = b.to_ascii_lowercase();
        }
        let k = &kbuf[..key.len()];

        let kind = match k {
            b"content" => {
                let mut v = value;
                let mut phrase = false;
                if v.first() == Some(&b'"') {
                    phrase = true;
                    v = &v[1..];
                    if v.last() == Some(&b'"') {
                        v = &v[..v.len() - 1];
                    }
                }
                if v.is_empty() {
                    return Some(false);
                }
                let text = self.fold_into(v);
                FilterKind::Content(ContentTerm { text, phrase })
            }
            b"ext" => {
                let mut list = ExtList::default();
                let mut truncated = false;
                for part0 in value.split(|&b| b == b',') {
                    let mut part = part0;
                    while part.first() == Some(&b'.') {
                        part = &part[1..];
                    }
                    if part.is_empty() {
                        continue;
                    }
                    if list.n == MAX_EXT {
                        truncated = true;
                        break;
                    }
                    list.items[list.n] = self.fold_into(part);
                    list.n += 1;
                }
                if list.n == 0 {
                    return Some(false);
                }
                if truncated {
                    self.set_error(raw_off);
                }
                FilterKind::Ext(list)
            }
            b"size" => {
                let Some(rg) = parse_size(value) else {
                    return Some(false);
                };
                FilterKind::Size(rg)
            }
            b"dm" => {
                let Some(rg) = parse_dm_zoned(value, now_ns, offset_at) else {
                    return Some(false);
                };
                FilterKind::Dm(rg)
            }
            b"path" => {
                if value.is_empty() {
                    return Some(false);
                }
                FilterKind::Path(self.fold_into(value))
            }
            b"in" => {
                if value.is_empty() || value == b"@" {
                    return Some(false);
                }
                FilterKind::In(self.copy_into(unquote(value)))
            }
            b"kind" => {
                let mut vbuf = [0u8; 16];
                if value.len() > vbuf.len() {
                    return Some(false);
                }
                for (idx, &b) in value.iter().enumerate() {
                    vbuf[idx] = b.to_ascii_lowercase();
                }
                let v = &vbuf[..value.len()];
                let kf = match v {
                    b"file" => KindFilter::File,
                    b"dir" | b"folder" => KindFilter::Dir,
                    b"package" => KindFilter::Package,
                    b"link" | b"symlink" => KindFilter::Symlink,
                    _ => return Some(false),
                };
                FilterKind::Kind(kf)
            }
            b"type" => {
                let mut bits: u8 = 0;
                let mut any = false;
                for part0 in value.split(|&b| b == b',') {
                    let part = trim_space_tab(part0);
                    if part.is_empty() {
                        continue;
                    }
                    let mut vbuf = [0u8; 16];
                    if part.len() > vbuf.len() {
                        return Some(false);
                    }
                    for (idx, &b) in part.iter().enumerate() {
                        vbuf[idx] = b.to_ascii_lowercase();
                    }
                    let v = &vbuf[..part.len()];
                    let Some(bit) = type_bit(v) else {
                        return Some(false);
                    };
                    bits |= bit;
                    any = true;
                }
                if !any {
                    return Some(false);
                }
                FilterKind::Types(bits)
            }
            b"name" => {
                let mut v = value;
                if v.len() >= 2 && v[0] == b'"' && v[v.len() - 1] == b'"' {
                    v = &v[1..v.len() - 1];
                }
                if v.is_empty() {
                    return Some(false);
                }
                FilterKind::Name(self.fold_into(v))
            }
            b"sort" => {
                if value.is_empty() {
                    return Some(false);
                }
                FilterKind::Sort(self.copy_into(value))
            }
            b"repo" => {
                if value.is_empty() {
                    return Some(false);
                }
                FilterKind::Repo(self.copy_into(unquote(value)))
            }
            b"is" => {
                let mut vbuf = [0u8; 16];
                if value.len() > vbuf.len() {
                    return Some(false);
                }
                for (idx, &b) in value.iter().enumerate() {
                    vbuf[idx] = b.to_ascii_lowercase();
                }
                let v = &vbuf[..value.len()];
                let flag = match v {
                    b"hidden" => IsFlag::Hidden,
                    b"cloud" => IsFlag::Cloud,
                    b"local" => IsFlag::Local,
                    b"offline" => IsFlag::Offline,
                    b"recent" => IsFlag::Recent,
                    _ => return Some(false),
                };
                FilterKind::Is(flag)
            }
            b"on" => {
                if value.is_empty() {
                    return Some(false);
                }
                FilterKind::On(self.copy_into(unquote(value)))
            }
            b"glob" => {
                if value.is_empty() {
                    return Some(false);
                }
                let mut pat = value;
                let mut anchored = pat.contains(&b'/');
                if let Some(rest) = pat.strip_prefix(b"**/")
                    && !rest.contains(&b'/')
                {
                    pat = rest;
                    anchored = false;
                }
                if pat.first() == Some(&b'/') {
                    pat = &pat[1..];
                }
                if pat.is_empty() {
                    return Some(false);
                }
                FilterKind::Glob(GlobTerm {
                    pattern: self.fold_ascii_into(pat),
                    anchored,
                })
            }
            b"re" | b"pathre" => {
                if value.is_empty() {
                    return Some(false);
                }
                let mut v = value;
                if v.len() >= 2 && v[0] == b'"' && v[v.len() - 1] == b'"' {
                    v = &v[1..v.len() - 1];
                }
                if v.is_empty() || v.len() > regex::MAX_PATTERN {
                    return Some(false);
                }
                if regex::Program::compile(v).is_err() {
                    return Some(false);
                }
                FilterKind::Re(RegexTerm {
                    pattern: self.copy_into(v),
                    on_path: k.len() == 6,
                })
            }
            b"tag" => {
                let mut list = TagList::default();
                for part0 in value.split(|&b| b == b',') {
                    let part = trim_space_tab(part0);
                    if part.is_empty() || part.len() > MAX_TAG_NAME_LEN {
                        continue;
                    }
                    if list.n == MAX_TAG_TERMS {
                        break;
                    }
                    list.items[list.n] = self.fold_ascii_into(part);
                    list.n += 1;
                }
                if list.n == 0 {
                    return Some(false);
                }
                FilterKind::Tag(list)
            }
            b"from" => {
                // A bare host. Schemes, paths, ports and wildcards are refused
                // so the filter never pretends to match more than a domain.
                let v = unquote(value);
                let v = v.strip_suffix(b".").unwrap_or(v);
                if v.is_empty()
                    || v.len() > 253
                    || v.first() == Some(&b'.')
                    || v.windows(2).any(|w| w == b"..")
                    || !v
                        .iter()
                        .all(|&b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
                {
                    return Some(false);
                }
                FilterKind::From(self.fold_ascii_into(v))
            }
            b"origin" => {
                let mut vbuf = [0u8; 16];
                if value.len() > vbuf.len() {
                    return Some(false);
                }
                for (idx, &b) in value.iter().enumerate() {
                    vbuf[idx] = b.to_ascii_lowercase();
                }
                FilterKind::Origin(match &vbuf[..value.len()] {
                    b"unknown" | b"missing" => OriginFilter::Unknown,
                    b"ambiguous" => OriginFilter::Ambiguous,
                    b"known" => OriginFilter::Known,
                    b"quarantined" | b"quarantine" => OriginFilter::Quarantined,
                    _ => return Some(false),
                })
            }
            b"sem" => {
                let mut v = trim_space_tab(value);
                if v.len() >= 2 && v[0] == b'"' && v[v.len() - 1] == b'"' {
                    v = &v[1..v.len() - 1];
                }
                v = trim_space_tab(v);
                if v.is_empty() {
                    return Some(false);
                }
                FilterKind::Sem(self.fold_into(v))
            }
            _ => return None,
        };

        if self.n_filters == MAX_FILTERS {
            self.set_error(raw_off);
            return Some(true);
        }
        self.filters[self.n_filters] = Filter {
            neg,
            raw_off: raw_off as u32,
            kind,
        };
        self.n_filters += 1;
        Some(true)
    }

    fn build_needle(&mut self) {
        let mut w = 0;
        for i in 0..self.n {
            if i > 0 {
                self.needle_buf[w] = b' ';
                w += 1;
            }
            let a = self.atoms[i];
            let start = a.text.off as usize;
            let cap = (a.text.len as usize).min(ATOM_CAP);
            self.needle_buf[w..w + cap].copy_from_slice(&self.buf[start..start + cap]);
            w += cap;
        }
        self.needle_len = w;
    }
}

#[inline]
fn unquote(value: &[u8]) -> &[u8] {
    if value.len() >= 2 && value[0] == b'"' && value[value.len() - 1] == b'"' {
        &value[1..value.len() - 1]
    } else {
        value
    }
}

#[inline]
fn trim_space_tab(mut s: &[u8]) -> &[u8] {
    while let Some(&b) = s.first() {
        if b == b' ' || b == b'\t' {
            s = &s[1..];
        } else {
            break;
        }
    }
    while let Some(&b) = s.last() {
        if b == b' ' || b == b'\t' {
            s = &s[..s.len() - 1];
        } else {
            break;
        }
    }
    s
}

#[inline]
fn is_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n')
}

fn is_sem_term(mut term: &[u8]) -> bool {
    if term.len() > 1 && term[0] == b'!' {
        term = &term[1..];
    }
    if term.len() < 4 || term[3] != b':' {
        return false;
    }
    term[..3].eq_ignore_ascii_case(b"sem")
}

fn is_filter_key(key: &[u8]) -> bool {
    if key.is_empty() || key.len() > 16 {
        return false;
    }
    const KEYS: &[&[u8]] = &[
        b"ext", b"path", b"dm", b"size", b"kind", b"in", b"repo", b"on", b"tag", b"content",
        b"glob", b"re", b"pathre", b"is", b"type", b"name", b"sort", b"from", b"origin",
    ];
    KEYS.iter().any(|&known| key.eq_ignore_ascii_case(known))
}

fn is_regex_key(key: &[u8]) -> bool {
    key.eq_ignore_ascii_case(b"re") || key.eq_ignore_ascii_case(b"pathre")
}

/// A term value keeps quotes together, including spaces and parentheses inside
/// them. Grammar delimiters stop it only outside a quote.
fn scan_quoted_term(raw: &[u8], start: usize) -> usize {
    let mut j = start;
    let mut quoted = false;
    while j < raw.len() {
        let b = raw[j];
        if b == b'"' {
            quoted = !quoted;
        } else if !quoted && (is_ws(b) || b == b'(' || b == b')') {
            break;
        }
        j += 1;
    }
    j
}

/// A regex value owns balanced parentheses, escapes and character classes.
/// It ends at whitespace outside a class or at a `)` that closes the Boolean
/// group rather than the pattern.
fn scan_regex_value(raw: &[u8], start: usize) -> usize {
    let mut i = start;
    if i < raw.len() && raw[i] == b'"' {
        i += 1;
        while i < raw.len() {
            match raw[i] {
                b'\\' => i = (i + 2).min(raw.len()),
                b'"' => return i + 1,
                _ => i += 1,
            }
        }
        return i;
    }
    let mut depth = 0usize;
    let mut in_class = false;
    let mut escaped = false;
    while i < raw.len() {
        let b = raw[i];
        if escaped {
            escaped = false;
            i += 1;
            continue;
        }
        if b == b'\\' {
            escaped = true;
            i += 1;
            continue;
        }
        if in_class {
            if b == b']' {
                in_class = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'[' => {
                in_class = true;
                i += 1;
                if i < raw.len() && raw[i] == b'^' {
                    i += 1;
                }
                // A `]` immediately after `[` or `[^` is a literal member.
                if i < raw.len() && raw[i] == b']' {
                    i += 1;
                }
            }
            b'(' => {
                depth += 1;
                i += 1;
            }
            b')' => {
                if depth == 0 {
                    break;
                }
                depth -= 1;
                i += 1;
            }
            b if is_ws(b) => break,
            _ => i += 1,
        }
    }
    i
}

fn is_filter_token(mut token: &[u8]) -> bool {
    if token.len() > 1 && token[0] == b'!' {
        token = &token[1..];
    }
    let Some(colon) = token.iter().position(|&b| b == b':') else {
        return false;
    };
    if colon == 0 {
        return false;
    }
    is_filter_key(&token[..colon])
}

#[inline]
pub fn is_acronym_candidate(folded: &[u8]) -> bool {
    if !(ACRONYM_MIN..=ACRONYM_MAX).contains(&folded.len()) {
        return false;
    }
    folded.iter().all(|&b| b.is_ascii_lowercase())
}

// ---------------------------------------------------------------------------
// size:

struct SizeNum {
    num: f64,
    mult: Option<f64>,
}

fn parse_size_num(s: &[u8]) -> Option<SizeNum> {
    if s.is_empty() {
        return None;
    }
    let mut i = 0;
    while i < s.len() && (s[i].is_ascii_digit() || s[i] == b'.') {
        i += 1;
    }
    if i == 0 {
        return None;
    }
    // Zig's `std.fmt.parseFloat` rejects leading/trailing dots like `.5` or `1.`
    // Wait: let's check how `1.5k..` is passed: `parseSize` splits on `..` first!
    // Still, check for valid float string:
    let num_str = std::str::from_utf8(&s[..i]).ok()?;
    let num: f64 = num_str.parse().ok()?;
    if num < 0.0 || num.is_nan() {
        return None;
    }
    let unit_raw = &s[i..];
    if unit_raw.is_empty() {
        return Some(SizeNum { num, mult: None });
    }
    if unit_raw.len() > 4 {
        return None;
    }
    let mut ubuf = [0u8; 4];
    for (idx, &b) in unit_raw.iter().enumerate() {
        ubuf[idx] = b.to_ascii_lowercase();
    }
    let unit = &ubuf[..unit_raw.len()];
    let mult = match unit {
        b"b" => 1.0,
        b"k" | b"kb" => 1024.0,
        b"m" | b"mb" => 1024.0 * 1024.0,
        b"g" | b"gb" => 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    Some(SizeNum {
        num,
        mult: Some(mult),
    })
}

fn to_bytes(n: SizeNum, default_mult: f64) -> Option<i64> {
    let v = n.num * n.mult.unwrap_or(default_mult);
    if v > 9.0e18 {
        return None;
    }
    Some(v as i64)
}

fn parse_bytes(s: &[u8]) -> Option<i64> {
    to_bytes(parse_size_num(s)?, 1.0)
}

pub fn parse_size(v: &[u8]) -> Option<Range> {
    if v.is_empty() {
        return None;
    }
    if let Some(rest) = v.strip_prefix(b">") {
        let n = parse_bytes(rest)?;
        return Some(Range {
            min: Some(n + 1),
            max: None,
        });
    }
    if let Some(rest) = v.strip_prefix(b"<") {
        let n = parse_bytes(rest)?;
        return Some(Range {
            min: None,
            max: Some(n - 1),
        });
    }
    if let Some(dd) = v.windows(2).position(|w| w == b"..") {
        let lo_s = &v[..dd];
        let hi_s = &v[dd + 2..];
        if lo_s.is_empty() && hi_s.is_empty() {
            return None;
        }
        let mut r = Range::default();
        let mut hi_mult = 1.0;
        if !hi_s.is_empty() {
            let hi = parse_size_num(hi_s)?;
            hi_mult = hi.mult.unwrap_or(1.0);
            r.max = Some(to_bytes(hi, 1.0)?);
        }
        if !lo_s.is_empty() {
            r.min = Some(to_bytes(parse_size_num(lo_s)?, hi_mult)?);
        }
        return Some(r);
    }
    let n = parse_bytes(v)?;
    Some(Range {
        min: Some(n),
        max: Some(n),
    })
}

// ---------------------------------------------------------------------------
// dm:

/// Local calendar arithmetic over a zone given as "offset in effect at UTC
/// instant t". Every day boundary is resolved with the offset of that
/// boundary, not today's, so `dm:<date>` in the other DST season and the
/// 23/25-hour transition days are exact (L-11). A fixed-offset closure gives
/// exactly the legacy arithmetic.
struct Local<'a> {
    offset_at: &'a mut dyn FnMut(i64) -> i64,
    today_days: i64,
}

impl<'a> Local<'a> {
    fn new(now_s: i64, offset_at: &'a mut dyn FnMut(i64) -> i64) -> Self {
        let today_days = (now_s + offset_at(now_s)).div_euclid(DAY_S);
        Self {
            offset_at,
            today_days,
        }
    }

    fn day_start(&mut self, y: i64, m: i64, d: i64) -> i64 {
        self.day_number_start(days_from_civil(y, m, d))
    }

    /// First UTC second whose local wall clock is on or after local midnight
    /// of day number `days` (days since 1970-01-01, local calendar).
    fn day_number_start(&mut self, days: i64) -> i64 {
        local_wall_to_utc(days * DAY_S, &mut *self.offset_at)
    }
}

/// Maps local wall-clock seconds `wall` to the earliest UTC instant showing
/// that wall time. In a spring-forward gap (wall time skipped) it returns the
/// transition instant, i.e. the first instant whose wall clock is past `wall`.
fn local_wall_to_utc(wall: i64, offset_at: &mut dyn FnMut(i64) -> i64) -> i64 {
    // |offset| < 1 day, so the offsets one day either side bracket the instant.
    let before = offset_at(wall - DAY_S);
    let after = offset_at(wall + DAY_S);
    let mut best: Option<i64> = None;
    for off in [before, after] {
        let u = wall - off;
        if u + offset_at(u) == wall {
            best = Some(best.map_or(u, |b: i64| b.min(u)));
        }
    }
    if let Some(u) = best {
        return u;
    }
    if before == after {
        return wall - before;
    }
    // Gap: the smallest u in the bracket whose wall clock reaches `wall`.
    let (mut lo, mut hi) = {
        let (a, b) = (wall - before, wall - after);
        (a.min(b), a.max(b))
    };
    if hi + offset_at(hi) < wall {
        return hi;
    }
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if mid + offset_at(mid) >= wall {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    lo
}

/// Howard Hinnant's `days_from_civil`.
pub fn days_from_civil(y0: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y0 - 1 } else { y0 };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9).rem_euclid(12);
    let doy = (153 * mp + 2).div_euclid(5) + d - 1;
    let doe = yoe * 365 + yoe.div_euclid(4) - yoe.div_euclid(100) + doy;
    era * 146_097 + doe - 719_468
}

fn parse_int_slice(s: &[u8]) -> Option<i64> {
    if s.is_empty() {
        return None;
    }
    // Match Zig's `std.fmt.parseInt(i64, s, 10)`
    let st = std::str::from_utf8(s).ok()?;
    st.parse::<i64>().ok()
}

struct Interval {
    lo: Option<i64>,
    hi: Option<i64>,
}

fn parse_dm_body(v: &[u8], now_s: i64, loc: &mut Local<'_>) -> Option<Interval> {
    let mut vbuf = [0u8; 16];
    if v.is_empty() || v.len() > vbuf.len() {
        return None;
    }
    for (idx, &b) in v.iter().enumerate() {
        vbuf[idx] = b.to_ascii_lowercase();
    }
    let s = &vbuf[..v.len()];
    if s == b"today" || s == b"yesterday" {
        let day = loc.today_days - i64::from(s == b"yesterday");
        return Some(Interval {
            lo: Some(loc.day_number_start(day)),
            hi: Some(loc.day_number_start(day + 1)),
        });
    }
    if s[0].is_ascii_digit() && !s.contains(&b'-') {
        let unit = s[s.len() - 1];
        let n = parse_int_slice(&s[..s.len() - 1])?;
        if n < 0 {
            return None;
        }
        let secs = match unit {
            b'd' => DAY_S,
            b'w' => 7 * DAY_S,
            b'm' => 30 * DAY_S,
            b'y' => 365 * DAY_S,
            _ => return None,
        };
        let duration = n.checked_mul(secs)?;
        return Some(Interval {
            lo: Some(now_s.checked_sub(duration)?),
            hi: None,
        });
    }
    let mut it = s.split(|&b| b == b'-');
    let ys = it.next()?;
    let ms = it.next()?;
    let ds = it.next();
    if it.next().is_some() {
        return None;
    }
    if ys.len() != 4 || ms.is_empty() || ms.len() > 2 {
        return None;
    }
    let y = parse_int_slice(ys)?;
    let m = parse_int_slice(ms)?;
    if !(1..=12).contains(&m) {
        return None;
    }
    if let Some(dstr) = ds {
        if dstr.is_empty() || dstr.len() > 2 {
            return None;
        }
        let d = parse_int_slice(dstr)?;
        let leap = y.rem_euclid(4) == 0 && (y.rem_euclid(100) != 0 || y.rem_euclid(400) == 0);
        let days = match m {
            2 => {
                if leap {
                    29
                } else {
                    28
                }
            }
            4 | 6 | 9 | 11 => 30,
            _ => 31,
        };
        if !(1..=days).contains(&d) {
            return None;
        }
        let days = days_from_civil(y, m, d);
        return Some(Interval {
            lo: Some(loc.day_number_start(days)),
            hi: Some(loc.day_number_start(days + 1)),
        });
    }
    let lo = loc.day_start(y, m, 1);
    let hi = if m == 12 {
        loc.day_start(y + 1, 1, 1)
    } else {
        loc.day_start(y, m + 1, 1)
    };
    Some(Interval {
        lo: Some(lo),
        hi: Some(hi),
    })
}

/// `dm:` with one fixed UTC offset (legacy arithmetic; see [`parse_dm_zoned`]).
pub fn parse_dm(v: &[u8], now_ns: i64, gmtoff_s: i64) -> Option<Range> {
    parse_dm_zoned(v, now_ns, &mut |_| gmtoff_s)
}

/// `dm:` where `offset_at(t)` is the local UTC offset at UTC instant `t`.
pub fn parse_dm_zoned(
    v: &[u8],
    now_ns: i64,
    offset_at: &mut dyn FnMut(i64) -> i64,
) -> Option<Range> {
    if v.is_empty() {
        return None;
    }
    let now_s = now_ns.div_euclid(NS_PER_S);
    let mut loc = Local::new(now_s, offset_at);
    let (op, body) = if v[0] == b'>' || v[0] == b'<' {
        (v[0], &v[1..])
    } else {
        (0u8, v)
    };
    let iv = parse_dm_body(body, now_s, &mut loc)?;
    let lo = iv.lo?.checked_mul(NS_PER_S)?;
    let relative = iv.hi.is_none();
    match op {
        b'>' => {
            if relative {
                Some(Range {
                    min: None,
                    max: Some(lo.checked_sub(1)?),
                })
            } else {
                Some(Range {
                    min: Some(lo),
                    max: None,
                })
            }
        }
        b'<' => {
            if relative {
                Some(Range {
                    min: Some(lo),
                    max: None,
                })
            } else {
                Some(Range {
                    min: None,
                    max: Some(lo.checked_sub(1)?),
                })
            }
        }
        _ => {
            let mut r = Range {
                min: Some(lo),
                max: None,
            };
            if let Some(h) = iv.hi {
                let end = h.checked_mul(NS_PER_S)?;
                r.max = Some(end.checked_sub(1)?);
            }
            Some(r)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lazy_timezone_preserves_midnight_bounds_and_refreshes_each_query() {
        let day = days_from_civil(2026, 1, 1);
        let now = (day * DAY_S + 1800) * NS_PER_S;
        let mut plain = Query::default();
        plain.parse(b"\"dm:today\" name:alpha", now, &mut || {
            panic!("non-date queries must not resolve the timezone")
        });
        assert_eq!(plain.atom_text(&plain.atoms[0]), b"dm:today");
        assert_eq!(plain.n_filters, 1);
        for offset in [-3600, 3600] {
            let mut calls = 0;
            let mut q = Query::default();
            q.parse(b"!DM:today dm:yesterday", now, &mut || {
                calls += 1;
                offset + (calls - 1) * 3600
            });
            assert_eq!(calls, 1);
            assert_eq!(q.filter_error, 0);
            assert_eq!(q.n_filters, 2);
            assert!(q.filters[0].neg);
            let local_day = if offset < 0 { day - 1 } else { day };
            let midnight = (local_day * DAY_S - offset) * NS_PER_S;
            assert_eq!(
                q.filters[0].kind,
                FilterKind::Dm(Range {
                    min: Some(midnight),
                    max: Some(midnight + DAY_S * NS_PER_S - 1),
                })
            );
            assert_eq!(
                q.filters[1].kind,
                FilterKind::Dm(Range {
                    min: Some(midnight - DAY_S * NS_PER_S),
                    max: Some(midnight - 1),
                })
            );
        }
    }

    /// America/Los_Angeles 2026 rules: PDT (-7 h) from 2026-03-08 10:00Z to
    /// 2026-11-01 09:00Z, PST (-8 h) otherwise.
    fn la_2026(t: i64) -> i64 {
        let start = days_from_civil(2026, 3, 8) * DAY_S + 10 * 3600;
        let end = days_from_civil(2026, 11, 1) * DAY_S + 9 * 3600;
        if (start..end).contains(&t) {
            -7 * 3600
        } else {
            -8 * 3600
        }
    }

    fn dm_zoned(v: &str, now_s: i64, zone: fn(i64) -> i64) -> (i64, i64) {
        let mut q = Query::default();
        q.parse_zoned(format!("x dm:{v}").as_bytes(), now_s * NS_PER_S, &mut |t| {
            zone(t)
        });
        assert_eq!(q.filter_error, 0, "{v}");
        let FilterKind::Dm(r) = q.filters[0].kind else {
            panic!("dm filter expected")
        };
        (r.min.unwrap() / NS_PER_S, (r.max.unwrap() + 1) / NS_PER_S)
    }

    fn utc(y: i64, m: i64, d: i64, h: i64) -> i64 {
        days_from_civil(y, m, d) * DAY_S + h * 3600
    }

    #[test]
    fn l11_absolute_dates_use_the_offset_of_that_date_not_today() {
        // "Now" in PDT (summer) and in PST (winter): the answer must not move.
        for now in [utc(2026, 7, 1, 20), utc(2026, 12, 1, 20)] {
            assert_eq!(
                dm_zoned("2026-01-15", now, la_2026),
                (utc(2026, 1, 15, 8), utc(2026, 1, 16, 8))
            );
            assert_eq!(
                dm_zoned("2026-07-15", now, la_2026),
                (utc(2026, 7, 15, 7), utc(2026, 7, 16, 7))
            );
            // Transition days are 23 and 25 hours long.
            assert_eq!(
                dm_zoned("2026-03-08", now, la_2026),
                (utc(2026, 3, 8, 8), utc(2026, 3, 9, 7))
            );
            assert_eq!(
                dm_zoned("2026-11-01", now, la_2026),
                (utc(2026, 11, 1, 7), utc(2026, 11, 2, 8))
            );
            // A whole month spanning a transition.
            assert_eq!(
                dm_zoned("2026-03", now, la_2026),
                (utc(2026, 3, 1, 8), utc(2026, 4, 1, 7))
            );
        }
        // today/yesterday on the day after spring-forward: yesterday is 23 h.
        let now = utc(2026, 3, 9, 20);
        assert_eq!(
            dm_zoned("today", now, la_2026),
            (utc(2026, 3, 9, 7), utc(2026, 3, 10, 7))
        );
        assert_eq!(
            dm_zoned("yesterday", now, la_2026),
            (utc(2026, 3, 8, 8), utc(2026, 3, 9, 7))
        );
    }

    #[test]
    fn l11_midnight_gap_and_midnight_overlap_resolve_to_the_first_instant_of_the_day() {
        // Santiago-like: at 04:00Z on 2026-09-06 the clock jumps 00:00 -> 01:00
        // (-4 h -> -3 h), so local midnight does not exist that day.
        fn gap(t: i64) -> i64 {
            if t >= utc(2026, 9, 6, 4) {
                -3 * 3600
            } else {
                -4 * 3600
            }
        }
        let now = utc(2026, 12, 1, 12);
        assert_eq!(
            dm_zoned("2026-09-06", now, gap),
            (utc(2026, 9, 6, 4), utc(2026, 9, 7, 3))
        );
        assert_eq!(
            dm_zoned("2026-09-05", now, gap),
            (utc(2026, 9, 5, 4), utc(2026, 9, 6, 4))
        );
        // Fall back at 01:00 local to 00:00 (-3 h -> -4 h at 04:00Z): the
        // 00:xx hour happens twice; the day starts at the first midnight.
        fn overlap(t: i64) -> i64 {
            if t >= utc(2026, 4, 5, 4) {
                -4 * 3600
            } else {
                -3 * 3600
            }
        }
        assert_eq!(
            dm_zoned("2026-04-05", now, overlap),
            (utc(2026, 4, 5, 3), utc(2026, 4, 6, 4))
        );
    }

    #[test]
    fn l11_fixed_offset_parse_keeps_the_legacy_arithmetic() {
        for off in [-8 * 3600, 0, 19_800] {
            let a = parse_dm(b"2026-01-15", 0, off).unwrap();
            assert_eq!(
                a.min,
                Some((days_from_civil(2026, 1, 15) * DAY_S - off) * NS_PER_S)
            );
            assert_eq!(
                a.max,
                Some((days_from_civil(2026, 1, 16) * DAY_S - off) * NS_PER_S - 1)
            );
        }
    }

    #[test]
    fn parse_atoms_exact_negation_cap() {
        let mut q = Query::default();
        q.parse(b"Foo !bar \"Draft x\" baz:qux", 0, &mut || 0);
        assert_eq!(3, q.n);
        assert_eq!(b"foo", q.atom_text(&q.atoms[0]));
        assert!(q.atoms[0].acronym_ok);
        assert_eq!(b"draft x", q.atom_text(&q.atoms[1]));
        assert!(q.atoms[1].exact);
        assert_eq!(b"baz:qux", q.atom_text(&q.atoms[2]));
        assert_eq!(1, q.n_neg);
        assert_eq!(b"bar", q.atom_text(&q.neg[0]));
        assert_eq!(4, q.neg[0].raw_off);
        assert_eq!(0, q.filter_error);
        assert_eq!(b"foo draft x baz:qux", q.needle());

        let mut q9 = Query::default();
        q9.parse(b"a1 b2 c3 d4 e5 f6 g7 h8 qqq", 0, &mut || 0);
        assert_eq!(8, q9.n);
    }

    #[test]
    fn parse_filters_and_errors() {
        let now: i64 = 1_800_000_000 * NS_PER_S;
        let mut q = Query::default();
        q.parse(
            b"ext:Swift,.md size:>1mb dm:7d path:src/Foo in:@proj kind:dir !is:hidden",
            now,
            &mut || 0,
        );
        assert_eq!(0, q.n);
        assert_eq!(7, q.n_filters);
        assert_eq!(0, q.filter_error);
        assert!(q.filters_only());
        match q.filters[0].kind {
            FilterKind::Ext(ext) => {
                assert_eq!(2, ext.n);
                assert_eq!(b"swift", q.slice(ext.items[0]));
                assert_eq!(b"md", q.slice(ext.items[1]));
            }
            _ => panic!("expected ext"),
        }
        assert_eq!(
            FilterKind::Size(Range {
                min: Some(1024 * 1024 + 1),
                max: None
            }),
            q.filters[1].kind
        );
        assert_eq!(
            FilterKind::Dm(Range {
                min: Some(now - 7 * DAY_S * NS_PER_S),
                max: None
            }),
            q.filters[2].kind
        );
        match q.filters[3].kind {
            FilterKind::Path(s) => assert_eq!(b"src/foo", q.slice(s)),
            _ => panic!("expected path"),
        }
        match q.filters[4].kind {
            FilterKind::In(s) => assert_eq!(b"@proj", q.slice(s)),
            _ => panic!("expected in"),
        }
        assert_eq!(FilterKind::Kind(KindFilter::Dir), q.filters[5].kind);
        assert!(q.filters[6].neg);
        assert_eq!(FilterKind::Is(IsFlag::Hidden), q.filters[6].kind);

        let mut bad = Query::default();
        bad.parse(b"foo size:big ext: dm:2026-13", 0, &mut || 0);
        assert_eq!(5, bad.filter_error);
        assert_eq!(1, bad.n);
        assert_eq!(0, bad.n_filters);

        let mut ct = Query::default();
        ct.parse(
            b"content:Foo content:\"two words\" !content:x bar content:",
            0,
            &mut || 0,
        );
        assert_eq!(3, ct.n_filters);
        match ct.filters[0].kind {
            FilterKind::Content(c) => {
                assert_eq!(b"foo", ct.slice(c.text));
                assert!(!c.phrase);
            }
            _ => panic!("expected content"),
        }
        match ct.filters[1].kind {
            FilterKind::Content(c) => {
                assert_eq!(b"two words", ct.slice(c.text));
                assert!(c.phrase);
            }
            _ => panic!("expected content"),
        }
        assert!(ct.filters[2].neg);
        assert_eq!(1, ct.n);
        assert_eq!(b"bar", ct.atom_text(&ct.atoms[0]));
        assert_eq!(48, ct.filter_error);
    }

    #[test]
    fn size_and_dm_values() {
        assert_eq!(
            Range {
                min: Some(0),
                max: Some(0)
            },
            parse_size(b"0").unwrap()
        );
        assert_eq!(
            Range {
                min: None,
                max: Some(10 * 1024 - 1)
            },
            parse_size(b"<10kb").unwrap()
        );
        assert_eq!(
            Range {
                min: Some(1024 * 1024),
                max: Some(5 * 1024 * 1024)
            },
            parse_size(b"1..5mb").unwrap()
        );
        assert_eq!(
            Range {
                min: Some(1536),
                max: None
            },
            parse_size(b"1.5k..").unwrap()
        );
        assert!(parse_size(b"1..x").is_none());
        assert!(parse_size(b"").is_none());

        let now: i64 = 1_800_000_000 * NS_PER_S;
        let week = parse_dm(b"2w", now, 0).unwrap();
        assert_eq!(Some(now - 14 * DAY_S * NS_PER_S), week.min);
        assert!(week.max.is_none());
        let month = parse_dm(b"2026-09", now, 0).unwrap();
        assert_eq!(
            30 * DAY_S * NS_PER_S - 1,
            month.max.unwrap() - month.min.unwrap()
        );
        let day = parse_dm(b"2026-09-15", now, 0).unwrap();
        assert_eq!(DAY_S * NS_PER_S - 1, day.max.unwrap() - day.min.unwrap());
        let after = parse_dm(b">2026-01-01", now, 0).unwrap();
        assert!(after.max.is_none() && after.min.is_some());
        let before = parse_dm(b"<2026-01-01", now, 0).unwrap();
        assert!(before.min.is_none() && before.max.is_some());
        assert!(parse_dm(b"2026-00-01", now, 0).is_none());
        assert!(parse_dm(b"soon", now, 0).is_none());
        assert!(parse_dm(b"today", now, 0).is_some());
        assert!(
            parse_dm(b"yesterday", now, 0).unwrap().max.unwrap()
                < parse_dm(b"today", now, 0).unwrap().min.unwrap()
        );
    }

    #[test]
    fn test_days_from_civil() {
        assert_eq!(0, days_from_civil(1970, 1, 1));
        assert_eq!(20_711, days_from_civil(2026, 9, 15));
    }

    #[test]
    fn dm_out_of_range_absolute_dates_and_relative_counts_report_filter_errors() {
        for text in [
            b"dm:3000-01-01".as_slice(),
            b"dm:9223372036854775807d",
            b"dm:999999999999999d",
            b"dm:>3000-01-01",
            b"dm:<3000-01-01",
        ] {
            let mut q = Query::default();
            q.parse(text, 1_800_000_000 * NS_PER_S, &mut || 0);
            assert_ne!(0, q.filter_error);
        }
    }

    #[test]
    fn dm_open_ranges_need_only_the_used_bound_to_fit_nanoseconds() {
        for text in [b"dm:>2262-04-11".as_slice(), b"dm:<2262-04-11"] {
            let mut q = Query::default();
            q.parse(text, 1_800_000_000 * NS_PER_S, &mut || 0);
            assert_eq!(0, q.filter_error);
        }
    }

    #[test]
    fn unquoted_sem_stops_at_the_next_filter_quoted_sem_does_not() {
        let mut q = Query::default();
        q.parse(b"sem:the contractor invoice ext:txt", 0, &mut || 0);
        assert_eq!(0, q.filter_error);
        assert_eq!(2, q.n_filters);
        match q.filters[0].kind {
            FilterKind::Sem(s) => assert_eq!(b"the contractor invoice", q.slice(s)),
            _ => panic!("expected sem"),
        }
        match q.filters[1].kind {
            FilterKind::Ext(ext) => assert_eq!(b"txt", q.slice(ext.items[0])),
            _ => panic!("expected ext"),
        }

        let mut neg = Query::default();
        neg.parse(b"sem:keep this !ext:png name:report", 0, &mut || 0);
        assert_eq!(3, neg.n_filters);
        match neg.filters[0].kind {
            FilterKind::Sem(s) => assert_eq!(b"keep this", neg.slice(s)),
            _ => panic!("expected sem"),
        }
        assert!(neg.filters[1].neg);
        match neg.filters[2].kind {
            FilterKind::Name(s) => assert_eq!(b"report", neg.slice(s)),
            _ => panic!("expected name"),
        }

        let mut quoted = Query::default();
        quoted.parse(
            b"sem:\"the contractor ext:txt invoice\" ext:md",
            0,
            &mut || 0,
        );
        match quoted.filters[0].kind {
            FilterKind::Sem(s) => assert_eq!(b"the contractor ext:txt invoice", quoted.slice(s)),
            _ => panic!("expected sem"),
        }
        match quoted.filters[1].kind {
            FilterKind::Ext(ext) => {
                assert_eq!(1, ext.n);
                assert_eq!(b"md", quoted.slice(ext.items[0]));
            }
            _ => panic!("expected ext"),
        }

        let mut sort_stop = Query::default();
        sort_stop.parse(b"sem:invoice sort:mtime", 0, &mut || 0);
        match sort_stop.filters[0].kind {
            FilterKind::Sem(s) => assert_eq!(b"invoice", sort_stop.slice(s)),
            _ => panic!("expected sem"),
        }
        match sort_stop.filters[1].kind {
            FilterKind::Sort(s) => assert_eq!(b"mtime", sort_stop.slice(s)),
            _ => panic!("expected sort"),
        }
    }

    #[test]
    fn type_name_kind_folder_and_link() {
        let mut q = Query::default();
        q.parse(
            b"type:image,video !type:doc kind:folder kind:link name:Report",
            0,
            &mut || 0,
        );
        assert_eq!(0, q.filter_error);
        assert_eq!(5, q.n_filters);
        assert_eq!(
            FilterKind::Types(TYPE_IMAGE | TYPE_VIDEO),
            q.filters[0].kind
        );
        assert!(q.filters[1].neg);
        assert_eq!(FilterKind::Types(TYPE_DOC), q.filters[1].kind);
        assert_eq!(FilterKind::Kind(KindFilter::Dir), q.filters[2].kind);
        assert_eq!(FilterKind::Kind(KindFilter::Symlink), q.filters[3].kind);
        match q.filters[4].kind {
            FilterKind::Name(s) => assert_eq!(b"report", q.slice(s)),
            _ => panic!("expected name"),
        }
        assert!(ext_in_type(TYPE_IMAGE, b"jpg"));
        assert!(ext_in_type(TYPE_DOC, b"md"));
        assert!(!ext_in_type(TYPE_IMAGE, b"md"));

        let mut bad = Query::default();
        bad.parse(b"type:nope", 0, &mut || 0);
        assert_ne!(0, bad.filter_error);
        assert_eq!(0, bad.n_filters);
    }

    #[test]
    fn quoted_folder_and_repository_values_lose_only_surrounding_quotes() {
        let mut q = Query::default();
        q.parse(
            b"in:\"/Users/a/Project Space\" repo:\"Project Space\"",
            0,
            &mut || 0,
        );
        match q.filters[0].kind {
            FilterKind::In(s) => assert_eq!(b"/Users/a/Project Space", q.slice(s)),
            _ => panic!("expected in"),
        }
        match q.filters[1].kind {
            FilterKind::Repo(s) => assert_eq!(b"Project Space", q.slice(s)),
            _ => panic!("expected repo"),
        }
    }
}
