//! NFKD decomposition + simple case-fold tables (`engine/src/unicode.zig`).
//!
//! Uses the exact `vendor/unicode/*.bin` tables embedded via `include_bytes!`.

pub const FORMAT_VERSION: u32 = 1;
const HEADER: usize = 16;

pub static NFKD_BYTES: &[u8] = include_bytes!("../../../../vendor/unicode/nfkd.bin");
pub static CASEFOLD_BYTES: &[u8] = include_bytes!("../../../../vendor/unicode/casefold.bin");

pub const NFKD: Table<'static> = match Table::init(NFKD_BYTES) {
    Ok(t) => t,
    Err(_) => panic!("bad vendor/unicode/nfkd.bin"),
};
pub const CASEFOLD: Table<'static> = match Table::init(CASEFOLD_BYTES) {
    Ok(t) => t,
    Err(_) => panic!("bad vendor/unicode/casefold.bin"),
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TableError {
    BadUnicodeTable,
}

#[derive(Clone, Copy)]
pub struct Table<'a> {
    pub bytes: &'a [u8],
    pub count: u32,
    pub data_off: usize,
}

impl<'a> Table<'a> {
    pub const fn init(bytes: &'a [u8]) -> Result<Self, TableError> {
        if bytes.len() < HEADER {
            return Err(TableError::BadUnicodeTable);
        }
        if bytes[0] != b'F' || bytes[1] != b'U' || bytes[2] != b'N' || bytes[3] != b'I' {
            return Err(TableError::BadUnicodeTable);
        }
        let count = read_u32(bytes, 8);
        let data_off = HEADER + (count as usize) * 8;
        if data_off > bytes.len() {
            return Err(TableError::BadUnicodeTable);
        }
        Ok(Self {
            bytes,
            count,
            data_off,
        })
    }

    #[inline]
    pub fn version(&self) -> u32 {
        read_u32(self.bytes, 4)
    }

    /// Sequence stored for `cp`, or `None` when the table has no entry.
    #[inline]
    pub fn lookup(&self, cp: u32) -> Option<Seq<'a>> {
        let index_bytes = &self.bytes[HEADER..self.data_off];
        let mut lo: usize = 0;
        let mut hi: usize = self.count as usize;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let entry = &index_bytes[mid * 8..mid * 8 + 8];
            let k = u32::from_le_bytes([entry[0], entry[1], entry[2], entry[3]]);
            if k == cp {
                let off = u32::from_le_bytes([entry[4], entry[5], entry[6], entry[7]]);
                let base = self.data_off + (off as usize) * 4;
                if base + 4 > self.bytes.len() {
                    return None;
                }
                let len = read_u32(self.bytes, base);
                if base + 4 + (len as usize) * 4 > self.bytes.len() {
                    return None;
                }
                return Some(Seq {
                    bytes: self.bytes,
                    pos: base + 4,
                    len,
                });
            }
            if k < cp {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        None
    }
}

#[derive(Clone, Copy)]
pub struct Seq<'a> {
    pub bytes: &'a [u8],
    pub pos: usize,
    pub len: u32,
}

impl<'a> Seq<'a> {
    #[inline]
    pub fn at(&self, i: usize) -> u32 {
        read_u32(self.bytes, self.pos + i * 4) & 0x1F_FFFF
    }
}

#[inline]
const fn read_u32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

/// True for a combining mark that folding drops (`engine/src/unicode.zig:isMark`).
#[inline]
pub fn is_mark(cp: u32) -> bool {
    if cp < 0x300 {
        return false;
    }
    (cp <= 0x36F)
        || (0x483..=0x489).contains(&cp)
        || (0x591..=0x5BD).contains(&cp)
        || cp == 0x5BF
        || cp == 0x5C1
        || cp == 0x5C2
        || cp == 0x5C4
        || cp == 0x5C5
        || cp == 0x5C7
        || (0x610..=0x61A).contains(&cp)
        || (0x64B..=0x65F).contains(&cp)
        || cp == 0x670
        || (0x1AB0..=0x1AFF).contains(&cp)
        || (0x1DC0..=0x1DFF).contains(&cp)
        || (0x20D0..=0x20FF).contains(&cp)
        || cp == 0x3099
        || cp == 0x309A
        || (0xFE20..=0xFE2F).contains(&cp)
}

/// Simple case fold of one code point (identity when the table has none).
#[inline]
pub fn fold_cp(cp: u32) -> u32 {
    if cp < 0x80 {
        return if (b'A' as u32..=b'Z' as u32).contains(&cp) {
            cp | 0x20
        } else {
            cp
        };
    }
    if let Some(s) = CASEFOLD.lookup(cp)
        && s.len >= 1
    {
        return s.at(0);
    }
    cp
}

struct Writer<'a, 'm> {
    dst: &'a mut [u8],
    w: usize,
    map: Option<&'m mut [u16]>,
    raw: usize,
}

impl<'a, 'm> Writer<'a, 'm> {
    #[inline]
    fn put(&mut self, cp0: u32) -> bool {
        let cp = fold_cp(cp0);
        if is_mark(cp) {
            return true;
        }
        let w0 = self.w;
        if cp == 0xDF || cp == 0x1E9E {
            if self.w + 2 > self.dst.len() {
                return false;
            }
            self.dst[w0] = b's';
            self.dst[w0 + 1] = b's';
            self.w += 2;
        } else if cp < 0x80 {
            if self.w >= self.dst.len() {
                return false;
            }
            self.dst[self.w] = cp as u8;
            self.w += 1;
        } else {
            let Some(ch) = char::from_u32(cp) else {
                return true;
            };
            let n = ch.len_utf8();
            if self.w + n > self.dst.len() {
                return false;
            }
            ch.encode_utf8(&mut self.dst[self.w..]);
            self.w += n;
        }
        if let Some(m) = self.map.as_deref_mut() {
            let raw_u16 = self.raw.min(u16::MAX as usize) as u16;
            m[w0..self.w].fill(raw_u16);
        }
        true
    }
}

#[inline]
fn utf8_byte_sequence_length(first: u8) -> Option<usize> {
    match first {
        0x00..=0x7f => Some(1),
        0xc0..=0xdf => Some(2),
        0xe0..=0xef => Some(3),
        0xf0..=0xf7 => Some(4),
        _ => None,
    }
}

/// Decodes a UTF-8 sequence of length 2..=4 matching `std.unicode.utf8Decode` in Zig.
#[inline]
fn utf8_decode(bytes: &[u8]) -> Option<u32> {
    match bytes.len() {
        1 => {
            if bytes[0] < 0x80 {
                Some(u32::from(bytes[0]))
            } else {
                None
            }
        }
        2 => {
            let b0 = bytes[0];
            let b1 = bytes[1];
            if (b1 & 0xc0) != 0x80 {
                return None;
            }
            let cp = (u32::from(b0 & 0x1f) << 6) | u32::from(b1 & 0x3f);
            if cp < 0x80 {
                return None;
            }
            Some(cp)
        }
        3 => {
            let b0 = bytes[0];
            let b1 = bytes[1];
            let b2 = bytes[2];
            if (b1 & 0xc0) != 0x80 || (b2 & 0xc0) != 0x80 {
                return None;
            }
            let cp =
                (u32::from(b0 & 0x0f) << 12) | (u32::from(b1 & 0x3f) << 6) | u32::from(b2 & 0x3f);
            if cp < 0x800 || (0xd800..=0xdfff).contains(&cp) {
                return None;
            }
            Some(cp)
        }
        4 => {
            let b0 = bytes[0];
            let b1 = bytes[1];
            let b2 = bytes[2];
            let b3 = bytes[3];
            if (b1 & 0xc0) != 0x80 || (b2 & 0xc0) != 0x80 || (b3 & 0xc0) != 0x80 {
                return None;
            }
            let cp = (u32::from(b0 & 0x07) << 18)
                | (u32::from(b1 & 0x3f) << 12)
                | (u32::from(b2 & 0x3f) << 6)
                | u32::from(b3 & 0x3f);
            if !(0x10000..=0x10ffff).contains(&cp) {
                return None;
            }
            Some(cp)
        }
        _ => None,
    }
}

/// Folds `src` into `dst` starting at `dst[start..]` where `src[0..start]`
/// was already ASCII-folded by the caller. Invalid UTF-8 bytes are skipped.
pub fn fold_slow<'a>(dst: &'a mut [u8], src: &[u8], start: usize) -> &'a mut [u8] {
    fold_slow_inner(dst, src, start, None)
}

/// `fold_slow` that also records, for every written byte `dst[k]`, the raw
/// offset in `src` of the code point that produced it (`map[k]`), followed by
/// one sentinel `map[out.len]` = number of source bytes consumed.
pub fn fold_slow_map<'a>(
    dst: &'a mut [u8],
    src: &[u8],
    start: usize,
    map: Option<&mut [u16]>,
) -> &'a mut [u8] {
    fold_slow_inner(dst, src, start, map)
}

#[inline(always)]
fn fold_slow_inner<'a>(
    dst: &'a mut [u8],
    src: &[u8],
    start: usize,
    mut map: Option<&mut [u16]>,
) -> &'a mut [u8] {
    if let Some(m) = map.as_deref_mut() {
        for (k, slot) in m[..start].iter_mut().enumerate() {
            *slot = k as u16;
        }
    }
    let mut out = Writer {
        dst,
        w: start,
        map,
        raw: 0,
    };
    let nfkd = NFKD;
    let mut i = start;
    let mut end = start;
    while i < src.len() {
        let b = src[i];
        out.raw = i;
        if b < 0x80 {
            if !out.put(u32::from(b)) {
                break;
            }
            i += 1;
            end = i;
            continue;
        }
        let Some(n) = utf8_byte_sequence_length(b) else {
            i += 1;
            continue;
        };
        if i + n > src.len() {
            break;
        }
        let Some(cp) = utf8_decode(&src[i..i + n]) else {
            i += 1;
            continue;
        };
        i += n;
        if let Some(seq) = nfkd.lookup(cp) {
            let mut stop = false;
            for k in 0..(seq.len as usize) {
                let d = seq.at(k);
                if k == 0 && seq.len >= 2 && d == 0x20 {
                    continue;
                }
                if !out.put(d) {
                    stop = true;
                    break;
                }
                end = i;
            }
            if stop {
                break;
            }
        } else {
            if !out.put(cp) {
                break;
            }
            end = i;
        }
    }
    let w = out.w;
    if let Some(m) = out.map
        && w < m.len()
    {
        m[w] = end.min(u16::MAX as usize) as u16;
    }
    &mut dst[..w]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables_load() {
        const { assert!(NFKD.count > 0) };
        const { assert!(CASEFOLD.count > 0) };
        assert_eq!(FORMAT_VERSION, NFKD.version());
        let e = NFKD.lookup(0xE9).unwrap();
        assert_eq!(2, e.len);
        assert_eq!(u32::from(b'e'), e.at(0));
        assert_eq!(0x301, e.at(1));
        assert!(NFKD.lookup(u32::from(b'a')).is_none());
        assert_eq!(0xE9, fold_cp(0xC9));
        assert_eq!(0x3B1, fold_cp(0x391));
    }

    #[test]
    fn fold_slow_fixtures() {
        let mut buf = [0u8; 64];
        assert_eq!(b"cafe", fold_slow(&mut buf, "caf\u{e9}".as_bytes(), 0));
        assert_eq!(b"cafe", fold_slow(&mut buf, "cafe\u{301}".as_bytes(), 0));
        assert_eq!(b"cafe", fold_slow(&mut buf, "CAF\u{c9}".as_bytes(), 0));
        assert_eq!(
            b"angstrom",
            fold_slow(&mut buf, "\u{c5}ngstr\u{f6}m".as_bytes(), 0)
        );
        assert_eq!(
            b"angstrom",
            fold_slow(&mut buf, "A\u{30a}ngstro\u{308}m".as_bytes(), 0)
        );
        assert_eq!(
            "\u{304b}".as_bytes(),
            fold_slow(&mut buf, "\u{304c}".as_bytes(), 0)
        );
        assert_eq!(
            "\u{304b}".as_bytes(),
            fold_slow(&mut buf, "\u{304b}\u{309b}".as_bytes(), 0)
        );
        assert_eq!(
            "\u{304b}".as_bytes(),
            fold_slow(&mut buf, "\u{304b}\u{3099}".as_bytes(), 0)
        );
        assert_eq!(
            "\u{304b}".as_bytes(),
            fold_slow(&mut buf, "\u{304b}".as_bytes(), 0)
        );
        assert_eq!(b"naive", fold_slow(&mut buf, "na\u{ef}ve".as_bytes(), 0));
        assert_eq!(b"naive", fold_slow(&mut buf, "nai\u{308}ve".as_bytes(), 0));
        assert_eq!(
            b"resume",
            fold_slow(&mut buf, "r\u{e9}sum\u{e9}".as_bytes(), 0)
        );
        assert_eq!(
            b"unicode name",
            fold_slow(&mut buf, "\u{dc}n\u{ef}code \u{d1}ame".as_bytes(), 0)
        );
        assert_eq!(b"strasse", fold_slow(&mut buf, "Stra\u{df}e".as_bytes(), 0));
        assert_eq!(
            b"strasse",
            fold_slow(&mut buf, "STRA\u{1e9e}E".as_bytes(), 0)
        );
        assert_eq!(
            b"istanbul",
            fold_slow(&mut buf, "\u{130}stanbul".as_bytes(), 0)
        );
        assert_eq!(
            "\u{2bc}n".as_bytes(),
            fold_slow(&mut buf, "\u{149}".as_bytes(), 0)
        );
        assert!(is_mark(0x301) && is_mark(0x3099) && is_mark(0x20D0) && is_mark(0xFE20));
        assert!(!is_mark(u32::from(b'a')) && !is_mark(0x304B) && !is_mark(0x2FF));
        assert_eq!(b"fi", fold_slow(&mut buf, "\u{fb01}".as_bytes(), 0));
        assert_eq!(b"a", fold_slow(&mut buf, "\u{ff21}".as_bytes(), 0));
        assert_eq!(b"2", fold_slow(&mut buf, "\u{b2}".as_bytes(), 0));
        assert_eq!(b"ab", fold_slow(&mut buf, b"a\xffb", 0));
        let mut tiny = [0u8; 5];
        assert_eq!(b"cafe", fold_slow(&mut tiny, "caf\u{e9}".as_bytes(), 0));
        assert_eq!(b"stra", fold_slow(&mut tiny, "stra\u{df}".as_bytes(), 0));
    }
}
