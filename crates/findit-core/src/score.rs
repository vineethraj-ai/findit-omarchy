//! Scalar Smith–Waterman (affine gaps) over the folded haystack (`engine/src/score.zig`),
//! plus standalone haystack / atom-span matcher matching `engine/src/search.zig`.

use crate::query::Query;
use crate::text::{fold, tokenize};

pub const MATCH: i32 = 12;
pub const PREFIX_BONUS: i32 = 12;
pub const DELIMITER_BONUS: i32 = 4;
pub const EXACT_BONUS: i32 = 8;
pub const MISMATCH: i32 = 3;
pub const GAP_OPEN: i32 = 5;
pub const GAP_EXTEND: i32 = 1;

pub const SEP: u8 = 0x1f;
pub const MAX_HAY: usize = 640;
pub const MAX_NEEDLE: usize = 8 * 64 + 7;

pub const ACRONYM_SCORE_CAP: u16 = 500;
pub const TIER_EXACT: u8 = 0;
pub const TIER_PREFIX: u8 = 1;
pub const TIER_BASE: u8 = 2;
pub const TIER_PATH: u8 = 3;
pub const TIER_ACRONYM: u8 = 4;
pub const MAX_SPANS_PER_HIT: usize = 64;
const RECENCY_WINDOW_NS: f64 = 30.0 * 24.0 * 3600.0 * 1e9;

/// Step of the clock that mtime recency is measured against (L-07).
pub const RECENCY_CLOCK_STEP_NS: i64 = 3600 * 1_000_000_000;

/// The "now" that mtime recency is ranked against: wall-clock `now_ns`
/// rounded *up* to the next whole UTC hour. Recency decays continuously, so
/// with the raw clock a rank boundary could be crossed between two queries a
/// second apart on an unchanged index (top-K membership and order flipping
/// mid-session). With this clock ranks are constant within an hour and can
/// only step at an hour boundary, at the same instant for every engine and
/// process. Rounding up keeps every past mtime at a non-negative age; one
/// rank unit is about 6.3 hours of recency, so ordering by `rank` is unchanged
/// in resolution. Filters (`dm:`) keep the raw clock.
pub fn recency_clock(now_ns: i64) -> i64 {
    let step = RECENCY_CLOCK_STEP_NS;
    now_ns
        .div_euclid(step)
        .saturating_add(i64::from(now_ns.rem_euclid(step) != 0))
        .saturating_mul(step)
}

pub struct Scratch {
    /// Two DP rows for `H` and two for `F`; the current/previous roles toggle
    /// by index instead of swapping 2.5 KiB arrays per needle byte (`score.zig`
    /// swaps the arrays; the results are identical, this is only cheaper).
    pub h: [[i32; MAX_HAY + 1]; 2],
    pub f: [[i32; MAX_HAY + 1]; 2],
    pub bonus: [i32; MAX_HAY + 1],
    pub is_delim: [bool; MAX_HAY + 1],
}

impl Default for Scratch {
    fn default() -> Self {
        Self {
            h: [[0; MAX_HAY + 1]; 2],
            f: [[0; MAX_HAY + 1]; 2],
            bonus: [0; MAX_HAY + 1],
            is_delim: [false; MAX_HAY + 1],
        }
    }
}

/// Splits the two-row bank into (`prev`, `cur`) mutable halves.
#[inline]
fn two_rows(
    bank: &mut [[i32; MAX_HAY + 1]; 2],
    prev: usize,
) -> (&mut [i32; MAX_HAY + 1], &mut [i32; MAX_HAY + 1]) {
    let (a, b) = bank.split_at_mut(1);
    if prev == 0 {
        (&mut a[0], &mut b[0])
    } else {
        (&mut b[0], &mut a[0])
    }
}

#[inline]
fn is_delim(b: u8) -> bool {
    b == SEP || fold::is_delim(b)
}

/// Maximum score a folded haystack can earn for `needle` with `atom_count` atoms.
#[inline]
pub fn sw_max(needle_len: usize, atom_count: usize) -> i32 {
    let n = needle_len as i32;
    let a = atom_count.max(1) as i32;
    1.max(MATCH * n + PREFIX_BONUS + EXACT_BONUS + DELIMITER_BONUS * a)
}

/// Local alignment score of `needle` in `hay` (both folded). A space in the
/// needle matches any delimiter byte in the haystack.
pub fn smith_waterman(s: &mut Scratch, needle: &[u8], hay: &[u8]) -> i32 {
    let n = needle.len().min(MAX_NEEDLE);
    let m = hay.len().min(MAX_HAY);
    if n == 0 || m == 0 {
        return 0;
    }

    let neg_inf = i32::MIN / 2;
    let mut best: i32 = 0;
    let mut prev = 0usize;
    s.h[prev][..=m].fill(0);
    s.f[prev][..=m].fill(neg_inf);
    for j in 1..=m {
        s.is_delim[j] = is_delim(hay[j - 1]);
        s.bonus[j] = if j == 1 {
            PREFIX_BONUS + DELIMITER_BONUS
        } else if s.is_delim[j - 1] {
            DELIMITER_BONUS
        } else {
            0
        };
    }

    for &nc in &needle[..n] {
        let cur = prev ^ 1;
        let space = nc == b' ';
        let (h_prev, h_cur) = two_rows(&mut s.h, prev);
        let (f_prev, f_cur) = two_rows(&mut s.f, prev);
        h_cur[0] = 0;
        f_cur[0] = neg_inf;
        let mut e: i32 = neg_inf;
        // Every slice below has length exactly `m`, so the loop indexes them
        // without bounds checks; `h_left` carries h_cur[j - 1] in a register.
        // Same recurrence and results as `score.zig`.
        let hay = &hay[..m];
        let is_delim = &s.is_delim[1..=m];
        let bonus = &s.bonus[1..=m];
        let h_diag = &h_prev[..m];
        let h_up = &h_prev[1..=m];
        let f_up = &f_prev[1..=m];
        let h_out = &mut h_cur[1..=m];
        let f_out = &mut f_cur[1..=m];
        let mut h_left = 0;
        for k in 0..m {
            let mut diag = h_diag[k];
            let matched = if space { is_delim[k] } else { nc == hay[k] };
            if matched {
                diag += MATCH;
                if !space {
                    diag += bonus[k];
                }
            } else {
                diag -= MISMATCH;
            }
            e = (h_left - GAP_OPEN).max(e - GAP_EXTEND);
            let f = (h_up[k] - GAP_OPEN).max(f_up[k] - GAP_EXTEND);
            f_out[k] = f;
            let h = diag.max(e.max(f)).max(0);
            h_out[k] = h;
            h_left = h;
            if h > best {
                best = h;
            }
        }
        prev = cur;
    }
    best
}

// ---------------------------------------------------------------------------
// Haystack builder + per-atom span matcher + candidate ranker (`search.zig`)

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Span {
    pub atom: u16,
    pub field: u16,
    pub start: u16,
    pub len: u16,
}

#[derive(Debug, Clone)]
pub struct MatchOut {
    pub mask: u32,
    pub spans: Vec<Span>,
    pub acronym: bool,
    pub all_in_base: bool,
}

impl Default for MatchOut {
    fn default() -> Self {
        Self {
            mask: 0,
            spans: Vec::with_capacity(8),
            acronym: false,
            all_in_base: true,
        }
    }
}

impl MatchOut {
    #[inline]
    pub fn clear(&mut self) {
        self.mask = 0;
        self.spans.clear();
        self.acronym = false;
        self.all_in_base = true;
    }

    #[inline]
    pub fn add(&mut self, atom: usize, field: u16, start: usize, len: usize) {
        if self.spans.len() < MAX_SPANS_PER_HIT {
            self.spans.push(Span {
                atom: atom as u16,
                field,
                start: start.min(u16::MAX as usize) as u16,
                len: len.min(u16::MAX as usize) as u16,
            });
        }
    }
}

pub struct Haystack {
    pub buf: [u8; MAX_HAY],
    pub map: [u16; MAX_HAY + 1],
    pub hay_len: usize,
    pub base_len: usize,
    pub parent_off: usize,
    pub parent_len: usize,
    pub fpath_off: usize,
    pub fpath_len: usize,
    pub fpath_tail: usize,
    pub base_mapped: bool,
    pub parent_mapped: bool,
    pub fpath_mapped: bool,
}

impl Default for Haystack {
    fn default() -> Self {
        Self {
            buf: [0; MAX_HAY],
            map: [0; MAX_HAY + 1],
            hay_len: 0,
            base_len: 0,
            parent_off: 0,
            parent_len: 0,
            fpath_off: 0,
            fpath_len: 0,
            fpath_tail: 0,
            base_mapped: false,
            parent_mapped: false,
            fpath_mapped: false,
        }
    }
}

#[inline]
pub fn path_basename(p: &[u8]) -> &[u8] {
    let mut end = p.len();
    while end > 0 && p[end - 1] == b'/' {
        end -= 1;
    }
    if end == 0 {
        return b"";
    }
    let trimmed = &p[..end];
    match trimmed.iter().rposition(|&b| b == b'/') {
        Some(idx) => &trimmed[idx + 1..],
        None => trimmed,
    }
}

#[inline]
pub fn path_dirname(p: &[u8]) -> Option<&[u8]> {
    let mut end = p.len();
    while end > 0 && p[end - 1] == b'/' {
        end -= 1;
    }
    if end == 0 {
        return None;
    }
    let trimmed = &p[..end];
    let mut slash = trimmed.iter().rposition(|&b| b == b'/')?;
    if slash == 0 {
        return Some(b"/");
    }
    while slash > 0 && trimmed[slash - 1] == b'/' {
        slash -= 1;
    }
    if slash == 0 {
        return Some(b"/");
    }
    Some(&trimmed[..slash])
}

impl Haystack {
    pub fn build_from_path(&mut self, raw_path: &[u8]) {
        let base_raw = path_basename(raw_path);
        let dir_raw = path_dirname(raw_path).unwrap_or(b"");
        let parent_raw = path_basename(dir_raw);
        self.build_from_parts(base_raw, parent_raw, raw_path);
    }

    pub fn build_from_parts(&mut self, base_raw: &[u8], parent_raw: &[u8], raw_path: &[u8]) {
        self.base_mapped = false;
        self.parent_mapped = false;
        self.fpath_mapped = false;
        let mut w = 0;
        let b_len = fold::fold_map(
            &mut self.buf[w..],
            base_raw,
            &mut self.map[w..],
            &mut self.base_mapped,
        )
        .len();
        self.base_len = b_len;
        w += b_len;
        if w < self.buf.len() {
            self.buf[w] = SEP;
            w += 1;
        }
        self.parent_off = w;
        let p_len = fold::fold_map(
            &mut self.buf[w..],
            parent_raw,
            &mut self.map[w..],
            &mut self.parent_mapped,
        )
        .len();
        self.parent_len = p_len;
        w += p_len;
        if w < self.buf.len() {
            self.buf[w] = SEP;
            w += 1;
        }
        let room = self.buf.len() - w;
        let src = if raw_path.len() > room {
            &raw_path[raw_path.len() - room..]
        } else {
            raw_path
        };
        self.fpath_off = w;
        self.fpath_tail = raw_path.len() - src.len();
        let fp_len = fold::fold_map(
            &mut self.buf[w..],
            src,
            &mut self.map[w..],
            &mut self.fpath_mapped,
        )
        .len();
        self.fpath_len = fp_len;
        w += fp_len;
        self.hay_len = w;
    }

    #[inline]
    pub fn hay(&self) -> &[u8] {
        &self.buf[..self.hay_len]
    }

    #[inline]
    pub fn base(&self) -> &[u8] {
        &self.buf[..self.base_len]
    }

    #[inline]
    pub fn parent(&self) -> &[u8] {
        &self.buf[self.parent_off..self.parent_off + self.parent_len]
    }

    #[inline]
    pub fn fpath(&self) -> &[u8] {
        &self.buf[self.fpath_off..self.fpath_off + self.fpath_len]
    }

    #[inline]
    pub fn base_range(&self, start: usize, len: usize) -> fold::Range {
        fold::raw_range(&self.map, self.base_len, self.base_mapped, start, len)
    }

    #[inline]
    pub fn parent_range(&self, start: usize, len: usize) -> fold::Range {
        fold::raw_range(
            &self.map[self.parent_off..],
            self.parent_len,
            self.parent_mapped,
            start,
            len,
        )
    }

    #[inline]
    pub fn fpath_range(&self, start: usize, len: usize) -> fold::Range {
        let r = fold::raw_range(
            &self.map[self.fpath_off..],
            self.fpath_len,
            self.fpath_mapped,
            start,
            len,
        );
        fold::Range {
            start: r.start + self.fpath_tail,
            len: r.len,
        }
    }
}

#[inline]
fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    memchr::memmem::find(haystack, needle)
}

fn acronym_match(base_raw: &[u8], t: &[u8], atom: usize, out: &mut MatchOut) -> bool {
    let mut ini = [0u8; tokenize::MAX_INITIALS];
    let mut starts = [0u16; tokenize::MAX_INITIALS];
    let s = tokenize::initials(base_raw, &mut ini, &mut starts);
    let Some(p) = find_subslice(s, t) else {
        return false;
    };
    for &st in &starts[p..p + t.len()] {
        out.add(atom, 0, st as usize, 1);
    }
    true
}

/// Per-atom matcher: populates `out` with spans and mask. Returns `false` when
/// an atom or negation fails (`engine/src/search.zig:matchAtoms`).
pub fn match_atoms(hay: &Haystack, base_raw: &[u8], q: &Query, out: &mut MatchOut) -> bool {
    match_atom_lists(hay, base_raw, q, q.positive_iter(), q.negated_iter(), out)
}

/// One OR branch. Atom indices in the mask/spans are local to the branch.
pub fn match_atoms_group(
    hay: &Haystack,
    base_raw: &[u8],
    q: &Query,
    group: &crate::query::Group,
    out: &mut MatchOut,
) -> bool {
    match_atom_lists(
        hay,
        base_raw,
        q,
        q.group_atoms(group),
        q.group_negated(group),
        out,
    )
}

fn match_atom_lists(
    hay: &Haystack,
    base_raw: &[u8],
    q: &Query,
    atoms: &[crate::query::Atom],
    negated: &[crate::query::Atom],
    out: &mut MatchOut,
) -> bool {
    out.clear();
    for (i, a) in atoms.iter().enumerate() {
        let bit = 1u32 << i;
        let t = q.atom_text(a);
        if let Some(p) = find_subslice(hay.base(), t) {
            let r = hay.base_range(p, t.len());
            out.add(i, 0, r.start, r.len);
            out.mask |= bit;
            continue;
        }
        if a.exact || t.len() == 1 {
            return false;
        }
        if a.acronym_ok && acronym_match(base_raw, t, i, out) {
            out.mask |= bit;
            out.acronym = true;
            continue;
        }
        let parent = hay.parent();
        if !parent.is_empty()
            && let Some(p) = find_subslice(parent, t)
        {
            let r = hay.parent_range(p, t.len());
            out.add(i, 1, r.start, r.len);
            out.mask |= bit;
            out.all_in_base = false;
            continue;
        }
        if let Some(p) = find_subslice(hay.fpath(), t) {
            let r = hay.fpath_range(p, t.len());
            out.add(i, 2, r.start, r.len);
            out.mask |= bit;
            out.all_in_base = false;
            continue;
        }
        return false;
    }
    !neg_drops_in(hay, q, negated)
}

fn neg_drops_in(hay: &Haystack, q: &Query, negated: &[crate::query::Atom]) -> bool {
    for a in negated {
        let t = q.atom_text(a);
        if find_subslice(hay.base(), t).is_some() {
            return true;
        }
        if a.exact || t.len() < 3 {
            continue;
        }
        if find_subslice(hay.fpath(), t).is_some() {
            return true;
        }
    }
    false
}

#[inline]
pub fn match_tier(exact: bool, prefix: bool, all_in_base: bool, acronym: bool) -> u8 {
    if acronym {
        TIER_ACRONYM
    } else if exact {
        TIER_EXACT
    } else if prefix {
        TIER_PREFIX
    } else if all_in_base {
        TIER_BASE
    } else {
        TIER_PATH
    }
}

#[inline]
pub fn stem_of(base: &[u8]) -> &[u8] {
    if let Some(dot) = base.iter().rposition(|&b| b == b'.')
        && dot > 0
    {
        return &base[..dot];
    }
    base
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateScore {
    pub sw_max: i32,
    pub raw_sw: i32,
    pub matched: bool,
    pub tier: u8,
    pub rank: u32,
    pub score: u16,
    pub mask: u32,
    pub acronym: bool,
    pub all_in_base: bool,
    pub spans: Vec<Span>,
}

/// Computes the exact Smith–Waterman + bonus + recency + tier + quantized rank/score
/// and match spans for `(q, raw_path)` at timestamp `now_ns`.
pub fn score_candidate(
    scratch: &mut Scratch,
    hay: &mut Haystack,
    m: &mut MatchOut,
    q: &Query,
    raw_path: &[u8],
    mtime_ns: i64,
    now_ns: i64,
) -> CandidateScore {
    let base_raw = path_basename(raw_path);
    hay.build_from_path(raw_path);
    let needle = q.needle();
    let max_sw = sw_max(needle.len(), q.n);
    let raw_sw = smith_waterman(scratch, needle, hay.hay());
    let matched = match_atoms(hay, base_raw, q, m);

    let stem = stem_of(hay.base());
    let exact = hay.base() == needle || stem == needle;
    let prefix = exact || hay.base().starts_with(needle);
    let sw_with_exact = if exact { raw_sw + EXACT_BONUS } else { raw_sw };
    let sw_norm = (sw_with_exact as f32 / max_sw as f32).min(1.0);
    let age = (now_ns - mtime_ns).max(0) as f64;
    let recency = (1.0 - age / RECENCY_WINDOW_NS).clamp(0.0, 1.0) as f32;
    let base_final = sw_norm
        + 0.35 * if exact { 1.0 } else { 0.0 }
        + 0.20 * if prefix { 1.0 } else { 0.0 }
        + 0.2 * recency;
    let tier = match_tier(exact, prefix, m.all_in_base, m.acronym);
    let mut rank = (base_final.max(0.0) / 1.75 * 1000.0) as u32;
    let mut s1000 = rank.min(1000) as u16;
    if tier == TIER_ACRONYM {
        s1000 = s1000.min(ACRONYM_SCORE_CAP);
        rank = rank.min(u32::from(ACRONYM_SCORE_CAP));
    }

    CandidateScore {
        sw_max: max_sw,
        raw_sw,
        matched,
        tier,
        rank,
        score: s1000,
        mask: m.mask,
        acronym: m.acronym,
        all_in_base: m.all_in_base,
        spans: if matched { m.spans.clone() } else { Vec::new() },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn l07_recency_clock_steps_on_whole_hours_and_holds_ranks_between_queries() {
        let h = RECENCY_CLOCK_STEP_NS;
        assert_eq!(recency_clock(10 * h), 10 * h);
        assert_eq!(recency_clock(10 * h + 1), 11 * h);
        assert_eq!(recency_clock(11 * h - 1), 11 * h);
        assert_eq!(recency_clock(-h - 1), -h);
        // A file whose raw-clock rank drops between two queries 3 s apart (a
        // bisected boundary) keeps one rank when both use the recency clock.
        let rank_at = |mtime: i64, now: i64| {
            let mut q = crate::query::Query::default();
            q.parse(b"quokkareport", 0, &mut || 0);
            let (mut sc, mut hay, mut m) =
                (Scratch::default(), Haystack::default(), MatchOut::default());
            score_candidate(
                &mut sc,
                &mut hay,
                &mut m,
                &q,
                b"/b1/quokkareport.txt",
                mtime,
                now,
            )
            .rank
        };
        let now = 1_790_000_000 * 1_000_000_000 + 1_234_567_890; // mid-hour
        let (mut lo, mut hi) = (now - 31 * 24 * h, now - 29 * 24 * h);
        let target = rank_at(lo, now) + 1; // first mtime with a higher raw rank
        while hi - lo > 1_000_000 {
            let mid = lo + (hi - lo) / 2;
            if rank_at(mid, now) >= target {
                hi = mid;
            } else {
                lo = mid;
            }
        }
        let mtime = hi + 1_500_000_000; // the boundary lies ~1.5 s ahead of "now"
        let later = now + 3_000_000_000;
        assert_ne!(
            rank_at(mtime, now),
            rank_at(mtime, later),
            "raw clock flips"
        );
        assert_eq!(
            rank_at(mtime, recency_clock(now)),
            rank_at(mtime, recency_clock(later)),
            "recency clock holds"
        );
    }

    #[test]
    fn sw_exact_and_weak() {
        let mut s = Scratch::default();
        let hay = b"foo\x1froot\x1f/tmp/root/foo";
        let score = smith_waterman(&mut s, b"foo", hay);
        let norm = (score + EXACT_BONUS) as f32 / sw_max(3, 1) as f32;
        assert!(norm >= 0.9);

        let weak = smith_waterman(
            &mut s,
            b"f",
            b"zzzz.txt\x1fdeep\x1f/a/very/long/path/that/has/f/zzzz.txt",
        );
        let wn = weak as f32 / sw_max(1, 1) as f32;
        assert!(wn <= 0.6);
    }

    #[test]
    fn sw_two_words_any_order_still_scores() {
        let mut s = Scratch::default();
        let a = smith_waterman(&mut s, b"foo bar", b"foo_bar.c\x1fx\x1f/x/foo_bar.c");
        let b = smith_waterman(&mut s, b"foo bar", b"foobar.swift\x1fx\x1f/x/foobar.swift");
        let c = smith_waterman(&mut s, b"foo bar", b"foo.txt\x1fbar\x1f/x/bar/foo.txt");
        assert!(a > b);
        assert!(a > c);
        assert!(b > 0);
        assert!(c > 0);
    }
}
