//! Case fold for the index, the query and the scoring haystack (`engine/src/fold.zig`).

use crate::text::unicode;

#[inline]
pub fn fold_byte(b: u8) -> u8 {
    if b.is_ascii_uppercase() { b | 0x20 } else { b }
}

/// Folds `src` into `dst` and returns the written slice. Truncates to
/// `dst.len()` (on a code point boundary for non-ASCII input).
pub fn fold<'a>(dst: &'a mut [u8], src: &[u8]) -> &'a mut [u8] {
    let n = dst.len().min(src.len());
    for i in 0..n {
        let s = src[i];
        if s >= 0x80 {
            return unicode::fold_slow(dst, src, i);
        }
        dst[i] = fold_byte(s);
    }
    &mut dst[..n]
}

/// `fold` that also records a folded -> raw byte map for non-ASCII input
/// (`unicode::fold_slow_map`) and sets `*mapped` when it did.
/// `map.len()` must be at least `dst.len() + 1`.
pub fn fold_map<'a>(
    dst: &'a mut [u8],
    src: &[u8],
    map: &mut [u16],
    mapped: &mut bool,
) -> &'a mut [u8] {
    let n = dst.len().min(src.len());
    for i in 0..n {
        let s = src[i];
        if s >= 0x80 {
            *mapped = true;
            return unicode::fold_slow_map(dst, src, i, Some(map));
        }
        dst[i] = fold_byte(s);
    }
    &mut dst[..n]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Range {
    pub start: usize,
    pub len: usize,
}

/// Raw byte range of the folded span `start..start+len`.
pub fn raw_range(map: &[u16], folded_len: usize, mapped: bool, start: usize, len: usize) -> Range {
    if !mapped || len == 0 || start >= folded_len {
        return Range { start, len };
    }
    let rs = map[start] as usize;
    let mut j = (start + len).min(folded_len);
    let key = map[j - 1];
    while j < folded_len && map[j] == key {
        j += 1;
    }
    let re = map[j] as usize;
    Range {
        start: rs,
        len: re - re.min(rs),
    }
}

/// ASCII-only in-place fold.
#[inline]
pub fn fold_in_place(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        *b = fold_byte(*b);
    }
}

/// Returns true if the ASCII byte separates tokens.
#[inline]
pub fn is_delim(b: u8) -> bool {
    b < 0x80 && !b.is_ascii_alphanumeric()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fold_basic() {
        let mut buf = [0u8; 64];
        assert_eq!(b"authservice.swift", fold(&mut buf, b"AuthService.swift"));
        assert_eq!(b"cafe", fold(&mut buf, b"Caf\xc3\xa9"));
        assert_eq!(b"", fold(&mut buf, b""));
    }

    #[test]
    fn fold_unicode_fixtures_both_ways() {
        let mut a = [0u8; 64];
        let mut b = [0u8; 64];
        let pairs: &[(&str, &str)] = &[
            ("caf\u{e9}", "cafe\u{301}"),
            ("\u{c5}ngstr\u{f6}m", "A\u{30a}ngstro\u{308}m"),
            ("\u{304c}", "\u{304b}\u{309b}"),
            ("\u{304c}", "\u{304b}\u{3099}"),
            ("Stra\u{df}e.txt", "stra\u{df}e.TXT"),
            ("na\u{ef}ve", "naive"),
            ("r\u{e9}sum\u{e9}", "resume"),
            ("\u{dc}n\u{ef}code \u{d1}ame.md", "unicode name.md"),
            ("Stra\u{df}e.txt", "strasse.txt"),
            ("\u{130}stanbul.txt", "istanbul.txt"),
            ("\u{304c}", "\u{304b}"),
        ];
        for &(p0, p1) in pairs {
            assert_eq!(fold(&mut a, p0.as_bytes()), fold(&mut b, p1.as_bytes()));
        }
    }

    #[test]
    fn fold_map_ascii_is_unmapped_non_ascii_maps_spans_back_to_raw_bytes() {
        let mut buf = [0u8; 64];
        let mut map = [0u16; 65];
        let mut mapped = false;
        let a = fold_map(&mut buf, b"Plain.TXT", &mut map, &mut mapped);
        assert!(!mapped);
        assert_eq!(b"plain.txt", a);
        let a_len = a.len();
        assert_eq!(
            Range { start: 6, len: 2 },
            raw_range(&map, a_len, mapped, 6, 2)
        );

        let src = "\u{304c}.txt".as_bytes();
        let g = fold_map(&mut buf, src, &mut map, &mut mapped);
        assert!(mapped);
        assert_eq!("\u{304b}.txt".as_bytes(), g);
        let g_len = g.len();
        let tx = g.windows(2).position(|w| w == b"tx").unwrap();
        assert_eq!(
            Range { start: 4, len: 2 },
            raw_range(&map, g_len, true, tx, 2)
        );
        assert_eq!(
            Range { start: 0, len: 3 },
            raw_range(&map, g_len, true, 0, 1)
        );
        assert_eq!(
            Range { start: 0, len: 3 },
            raw_range(&map, g_len, true, 0, 3)
        );
        assert_eq!(
            Range { start: 0, len: 7 },
            raw_range(&map, g_len, true, 0, 7)
        );
        assert_eq!(7, map[g_len]);

        let cafe = "caf\u{e9} menu.txt".as_bytes();
        mapped = false;
        let cm = fold_map(&mut buf, cafe, &mut map, &mut mapped);
        assert!(mapped);
        let cm_len = cm.len();
        let p = cm.windows(2).position(|w| w == b"tx").unwrap();
        let r = raw_range(&map, cm_len, mapped, p, 2);
        assert_eq!(b"tx", &cafe[r.start..r.start + r.len]);
        assert_eq!(11, r.start);
        let r2 = raw_range(&map, cm_len, mapped, 0, 4);
        assert_eq!("caf\u{e9}".as_bytes(), &cafe[r2.start..r2.start + r2.len]);

        for raw in ["na\u{ef}ve.txt".as_bytes(), "nai\u{308}ve.txt".as_bytes()] {
            mapped = false;
            let nv = fold_map(&mut buf, raw, &mut map, &mut mapped);
            assert!(mapped);
            assert_eq!(b"naive.txt", nv);
            let nv_len = nv.len();
            let q = nv.windows(5).position(|w| w == b"naive").unwrap();
            let rn = raw_range(&map, nv_len, mapped, q, 5);
            assert_eq!(&raw[0..raw.len() - 4], &raw[rn.start..rn.start + rn.len]);
            assert_eq!(
                Range { start: 0, len: 2 },
                raw_range(&map, nv_len, mapped, 0, 2)
            );
            let ri = raw_range(&map, nv_len, mapped, 0, 3);
            assert_eq!(&raw[0..raw.len() - 6], &raw[ri.start..ri.start + ri.len]);
        }

        mapped = false;
        let st = fold_map(
            &mut buf,
            "Stra\u{df}e.txt".as_bytes(),
            &mut map,
            &mut mapped,
        );
        assert_eq!(b"strasse.txt", st);
        let st_len = st.len();
        assert_eq!(
            Range { start: 4, len: 2 },
            raw_range(&map, st_len, mapped, 4, 1)
        );
        assert_eq!(
            Range { start: 4, len: 2 },
            raw_range(&map, st_len, mapped, 5, 1)
        );

        let mut tiny = [0u8; 5];
        let mut tmap = [0u16; 6];
        mapped = false;
        let t = fold_map(&mut tiny, "caf\u{e9}x".as_bytes(), &mut tmap, &mut mapped);
        assert!(mapped);
        assert_eq!(b"cafex", t);
        let t_len = t.len();
        assert_eq!(6, tmap[t_len]);
        assert_eq!(
            Range { start: 3, len: 2 },
            raw_range(&tmap, t_len, true, 3, 1)
        );

        let mut tiny4 = [0u8; 4];
        let mut tmap4 = [0u16; 5];
        mapped = false;
        let t4 = fold_map(&mut tiny4, "caf\u{e9}x".as_bytes(), &mut tmap4, &mut mapped);
        assert!(mapped);
        assert_eq!(b"cafe", t4);
        let t4_len = t4.len();
        assert_eq!(5, tmap4[t4_len]);
        assert_eq!(
            Range { start: 3, len: 2 },
            raw_range(&tmap4, t4_len, true, 3, 1)
        );
    }

    #[test]
    fn fold_ascii_fast_path_leaves_dst_sized_to_src() {
        let mut buf = [0u8; 4];
        assert_eq!(b"abcd", fold(&mut buf, b"ABCDEF"));
    }
}
