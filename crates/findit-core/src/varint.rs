//! Delta + varint coding for snapshot posting lists (`engine/src/varint.zig`).

use std::fmt;

/// Bytes a single LEB128-encoded `value` occupies.
#[inline]
pub fn encoded_len(mut value: u32) -> usize {
    let mut n = 1;
    while value >= 0x80 {
        value >>= 7;
        n += 1;
    }
    n
}

/// Writes `value` as LEB128 into `out`, returning the bytes written.
/// `out` must have room for `encoded_len(value)`.
#[inline]
pub fn encode(out: &mut [u8], mut value: u32) -> usize {
    let mut w = 0;
    while value >= 0x80 {
        out[w] = ((value & 0x7f) as u8) | 0x80;
        w += 1;
        value >>= 7;
    }
    out[w] = value as u8;
    w + 1
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeError {
    Malformed,
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DecodeError::Malformed => f.write_str("malformed varint"),
        }
    }
}

impl std::error::Error for DecodeError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Decoded {
    pub value: u32,
    pub len: usize,
}

/// Reads one LEB128 value from the front of `input`.
/// Rejects values that overflow `u32` or run off the end of the buffer.
#[inline]
pub fn decode(input: &[u8]) -> Result<Decoded, DecodeError> {
    let mut value: u64 = 0;
    let mut shift: u32 = 0;
    for (i, &byte) in input.iter().enumerate() {
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            let v32 = u32::try_from(value).map_err(|_| DecodeError::Malformed)?;
            return Ok(Decoded {
                value: v32,
                len: i + 1,
            });
        }
        if shift >= 28 {
            return Err(DecodeError::Malformed);
        }
        shift += 7;
    }
    Err(DecodeError::Malformed)
}

/// Bytes needed to encode `ids` (sorted ascending) as a posting list.
pub fn list_encoded_len(ids: &[u32]) -> usize {
    let mut n = encoded_len(ids.len() as u32);
    let mut prev: u32 = 0;
    for &id in ids {
        n += encoded_len(id - prev);
        prev = id;
    }
    n
}

/// Encodes a sorted, deduplicated posting list: a varint count, then one
/// varint per gap. Returns the bytes written.
pub fn encode_list(out: &mut [u8], ids: &[u32]) -> usize {
    let mut w = encode(out, ids.len() as u32);
    let mut prev: u32 = 0;
    for &id in ids {
        w += encode(&mut out[w..], id - prev);
        prev = id;
    }
    w
}

/// The count at the head of an encoded list, without decoding the rest.
#[inline]
pub fn list_count(input: &[u8]) -> Result<u32, DecodeError> {
    Ok(decode(input)?.value)
}

/// Decodes an encoded list into `out`, which must hold at least `list_count`
/// entries. Returns the decoded slice.
pub fn decode_list<'a>(input: &[u8], out: &'a mut [u32]) -> Result<&'a [u32], DecodeError> {
    let head = decode(input)?;
    let n = head.value as usize;
    if n > out.len() {
        return Err(DecodeError::Malformed);
    }
    let mut r = head.len;
    let mut prev: u32 = 0;
    for (i, slot) in out[..n].iter_mut().enumerate() {
        // Gap decode inlined: the one-byte case dominates posting lists.
        let gap = match input.get(r) {
            Some(&b) if b < 0x80 => {
                r += 1;
                u32::from(b)
            }
            Some(_) => {
                let d = decode(&input[r..])?;
                r += d.len;
                d.value
            }
            None => return Err(DecodeError::Malformed),
        };
        let id = prev.checked_add(gap).ok_or(DecodeError::Malformed)?;
        if i > 0 && gap == 0 {
            return Err(DecodeError::Malformed);
        }
        *slot = id;
        prev = id;
    }
    Ok(&out[..n])
}

/// Membership test over an encoded list, without materialising it.
pub fn contains_sorted_encoded(input: &[u8], id: u32) -> bool {
    let Ok(head) = decode(input) else {
        return false;
    };
    let n = head.value as usize;
    let mut r = head.len;
    let mut acc: u32 = 0;
    for _ in 0..n {
        let Ok(d) = decode(&input[r..]) else {
            return false;
        };
        r += d.len;
        let Some(next_acc) = acc.checked_add(d.value) else {
            return false;
        };
        acc = next_acc;
        if acc == id {
            return true;
        }
        if acc > id {
            return false;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varint_membership_without_decoding() {
        let ids = [2u32, 5, 9, 900, 5_000_000];
        let mut buf = vec![0u8; list_encoded_len(&ids)];
        encode_list(&mut buf, &ids);

        for id in ids {
            assert!(contains_sorted_encoded(&buf, id));
        }
        for id in [1u32, 3, 8, 899, 901, 4_999_999, 5_000_001] {
            assert!(!contains_sorted_encoded(&buf, id));
        }
        let mut empty = vec![0u8; list_encoded_len(&[])];
        encode_list(&mut empty, &[]);
        assert!(!contains_sorted_encoded(&empty, 1));
    }

    #[test]
    fn varint_single_values_round_trip() {
        let mut buf = [0u8; 8];
        for value in [
            0u32,
            1,
            127,
            128,
            255,
            300,
            16_383,
            16_384,
            1 << 24,
            u32::MAX,
        ] {
            let n = encode(&mut buf, value);
            assert_eq!(encoded_len(value), n);
            let back = decode(&buf[..n]).unwrap();
            assert_eq!(value, back.value);
            assert_eq!(n, back.len);
        }
    }

    #[test]
    fn varint_small_values_cost_one_byte() {
        assert_eq!(1, encoded_len(0));
        assert_eq!(1, encoded_len(127));
        assert_eq!(2, encoded_len(128));
        assert_eq!(5, encoded_len(u32::MAX));
    }

    #[test]
    fn varint_posting_lists_round_trip() {
        let cases: &[&[u32]] = &[
            &[],
            &[1],
            &[1, 2, 3, 4, 5],
            &[1, 1000, 1_000_000],
            &[7, 8, 9, 400, 401, 5_000_000],
        ];
        for ids in cases {
            let mut buf = vec![0u8; list_encoded_len(ids)];
            let n = encode_list(&mut buf, ids);
            assert_eq!(buf.len(), n);
            assert_eq!(ids.len() as u32, list_count(&buf).unwrap());

            let mut out = vec![0u32; ids.len()];
            let back = decode_list(&buf, &mut out).unwrap();
            assert_eq!(*ids, back);
        }
    }

    #[test]
    fn varint_dense_list_compresses_about_fourfold() {
        let ids: Vec<u32> = (1..=10_000).collect();
        let encoded = list_encoded_len(&ids);
        let raw = ids.len() * std::mem::size_of::<u32>();
        assert!(encoded < raw / 3);
    }

    #[test]
    fn varint_corrupt_input_is_rejected_not_guessed() {
        let mut out = [0u8; 8];
        let mut ids = [0u32; 8];

        assert_eq!(Err(DecodeError::Malformed), decode(&[0x80]));
        assert_eq!(Err(DecodeError::Malformed), decode(&[]));
        assert_eq!(
            Err(DecodeError::Malformed),
            decode(&[0x80, 0x80, 0x80, 0x80, 0x80, 0x01])
        );

        let n = encode(&mut out, 99);
        assert_eq!(
            Err(DecodeError::Malformed),
            decode_list(&out[..n], &mut ids[..2])
        );

        let mut buf = [0u8; 16];
        let mut w = encode(&mut buf, 3);
        w += encode(&mut buf[w..], 5);
        w += encode(&mut buf[w..], 0);
        w += encode(&mut buf[w..], 1);
        assert_eq!(
            Err(DecodeError::Malformed),
            decode_list(&buf[..w], &mut ids)
        );
    }
}
