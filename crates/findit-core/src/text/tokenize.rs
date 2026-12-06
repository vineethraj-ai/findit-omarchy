//! Haystack tokenizer (`engine/src/tokenize.zig`), plus trigram/bigram key
//! helpers from `engine/src/index.zig` and `engine/src/walk.zig`.

use crate::text::fold;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    Delim,
    Lower,
    Upper,
    Digit,
    Other,
}

#[inline]
fn classify(b: u8) -> Class {
    if b >= 0x80 {
        return Class::Other;
    }
    if b.is_ascii_lowercase() {
        return Class::Lower;
    }
    if b.is_ascii_uppercase() {
        return Class::Upper;
    }
    if b.is_ascii_digit() {
        return Class::Digit;
    }
    Class::Delim
}

#[inline]
fn is_letter(c: Class) -> bool {
    matches!(c, Class::Lower | Class::Upper | Class::Other)
}

#[inline]
fn boundary(prev: Class, cur: Class, nxt: Class) -> bool {
    if (prev == Class::Lower || prev == Class::Other) && cur == Class::Upper {
        return true;
    }
    if prev == Class::Upper && cur == Class::Upper && nxt == Class::Lower {
        return true;
    }
    if is_letter(prev) && cur == Class::Digit {
        return true;
    }
    if prev == Class::Digit && is_letter(cur) {
        return true;
    }
    false
}

/// Iterates raw (unfolded) token slices of `s`.
pub struct TokenIter<'a> {
    s: &'a [u8],
    i: usize,
}

impl<'a> TokenIter<'a> {
    #[inline]
    pub fn init(s: &'a [u8]) -> Self {
        Self { s, i: 0 }
    }

    #[inline]
    pub fn next_token(&mut self) -> Option<&'a [u8]> {
        let s = self.s;
        let mut i = self.i;
        while i < s.len() && classify(s[i]) == Class::Delim {
            i += 1;
        }
        if i >= s.len() {
            self.i = i;
            return None;
        }
        let start = i;
        let mut prev = classify(s[i]);
        i += 1;
        while i < s.len() {
            let cur = classify(s[i]);
            if cur == Class::Delim {
                break;
            }
            let nxt = if i + 1 < s.len() {
                classify(s[i + 1])
            } else {
                Class::Delim
            };
            if boundary(prev, cur, nxt) {
                break;
            }
            prev = cur;
            i += 1;
        }
        self.i = i;
        Some(&s[start..i])
    }
}

impl<'a> Iterator for TokenIter<'a> {
    type Item = &'a [u8];

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        self.next_token()
    }
}

/// Returns folded tokens, each allocated as a `Vec<u8>`.
pub fn tokenize(s: &[u8]) -> Vec<Vec<u8>> {
    let mut list = Vec::new();
    let mut it = TokenIter::init(s);
    while let Some(raw) = it.next_token() {
        let mut t = vec![0u8; 4 * raw.len()];
        let f_len = fold::fold(&mut t, raw).len();
        t.truncate(f_len);
        list.push(t);
    }
    list
}

// ---------------------------------------------------------------------------
// Acronym ("initials") key stream + trigram/bigram index keys

pub const ACRONYM_TAG: u32 = 1 << 24;
pub const MAX_INITIALS: usize = 32;

#[inline]
pub const fn acronym_key(a: u8, b: u8) -> u32 {
    ACRONYM_TAG | ((a as u32) << 8) | (b as u32)
}

#[inline]
pub const fn trigram_key(a: u8, b: u8, c: u8) -> u32 {
    ((a as u32) << 16) | ((b as u32) << 8) | (c as u32)
}

#[inline]
pub const fn bigram_key(a: u8, b: u8) -> u16 {
    ((a as u16) << 8) | (b as u16)
}

/// Folded first byte of every token of `raw` (at most `MAX_INITIALS`),
/// with the byte offset of each token in `raw` written to `starts`.
pub fn initials<'a>(
    raw: &[u8],
    out: &'a mut [u8; MAX_INITIALS],
    starts: &mut [u16; MAX_INITIALS],
) -> &'a [u8] {
    let mut it = TokenIter::init(raw);
    let mut n = 0;
    while let Some(tok) = it.next_token() {
        if n == MAX_INITIALS {
            break;
        }
        out[n] = fold::fold_byte(tok[0]);
        let off = tok.as_ptr() as usize - raw.as_ptr() as usize;
        starts[n] = off.min(u16::MAX as usize) as u16;
        n += 1;
    }
    &out[..n]
}

/// Appends the acronym keys of `raw` to `list`.
pub fn emit_acronym_keys(list: &mut Vec<u32>, raw: &[u8]) {
    let mut ini = [0u8; MAX_INITIALS];
    let mut starts = [0u16; MAX_INITIALS];
    let s = initials(raw, &mut ini, &mut starts);
    if s.len() < 2 {
        return;
    }
    for pair in s.windows(2) {
        list.push(acronym_key(pair[0], pair[1]));
    }
}

/// Emits trigram keys (and bigram keys if `bigrams`) for `folded` into scratch vectors.
pub fn emit_keys(folded: &[u8], bigrams: bool, tri: &mut Vec<u32>, bi: &mut Vec<u16>) {
    if bigrams && folded.len() >= 2 {
        for pair in folded.windows(2) {
            bi.push(bigram_key(pair[0], pair[1]));
        }
    }
    if folded.len() >= 3 {
        for trip in folded.windows(3) {
            tri.push(trigram_key(trip[0], trip[1], trip[2]));
        }
    }
}

/// Emits keys for every token of `raw` (folded). Bigrams are emitted only for 2-byte tokens.
pub fn emit_token_keys(raw: &[u8], tri: &mut Vec<u32>, bi: &mut Vec<u16>) {
    let mut buf = [0u8; 4 * 512];
    let mut it = TokenIter::init(raw);
    while let Some(tok) = it.next_token() {
        let f = fold::fold(&mut buf, &tok[..tok.len().min(512)]);
        emit_keys(f, f.len() == 2, tri, bi);
    }
}

/// Own keys of a basename (raw folded stream + tokens + acronym keys), sorted and deduplicated,
/// matching `index.zig:emitOwnKeys` and `walk.zig:ownKeys`.
pub fn own_keys(raw_name: &[u8]) -> (Vec<u32>, Vec<u16>) {
    let mut tri = Vec::new();
    let mut bi = Vec::new();
    let mut fbuf = [0u8; 4 * 1024];
    let folded = fold::fold(&mut fbuf, &raw_name[..raw_name.len().min(1024)]);
    emit_keys(folded, true, &mut tri, &mut bi);
    emit_token_keys(raw_name, &mut tri, &mut bi);
    emit_acronym_keys(&mut tri, raw_name);
    tri.sort_unstable();
    tri.dedup();
    bi.sort_unstable();
    bi.dedup();
    (tri, bi)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initials_and_acronym_keys() {
        let mut ini = [0u8; MAX_INITIALS];
        let mut starts = [0u16; MAX_INITIALS];
        assert_eq!(
            b"ass",
            initials(b"AuthService.swift", &mut ini, &mut starts)
        );
        assert_eq!(0, starts[0]);
        assert_eq!(4, starts[1]);
        assert_eq!(12, starts[2]);
        assert_eq!(b"", initials(b"", &mut ini, &mut starts));
        let mut list = Vec::new();
        emit_acronym_keys(&mut list, b"AuthService.swift");
        assert_eq!(
            &[acronym_key(b'a', b's'), acronym_key(b's', b's')],
            list.as_slice()
        );
        emit_acronym_keys(&mut list, b"README");
        assert_eq!(2, list.len());
    }

    fn expect_tokens(input: &str, expected: &str) {
        let toks = tokenize(input.as_bytes());
        let joined: Vec<String> = toks
            .iter()
            .map(|t| String::from_utf8(t.clone()).unwrap())
            .collect();
        assert_eq!(expected, joined.join(" "));
    }

    #[test]
    fn tokenizer_table() {
        expect_tokens("AuthService.swift", "auth service swift");
        expect_tokens("foo_bar-baz.qux", "foo bar baz qux");
        expect_tokens("v2Thing", "v 2 thing");
        expect_tokens("HTTPServer", "http server");
        expect_tokens("iOS15Beta", "i os 15 beta");
        expect_tokens("README", "readme");
        expect_tokens("a.b.c", "a b c");
        expect_tokens("src/foo/bar.rs", "src foo bar rs");
        expect_tokens("", "");
        expect_tokens("___", "");
    }
}
