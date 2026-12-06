//! Shared bounded readers for Apple binary (`bplist00`) and XML string-list
//! property lists used by Spotlight tags and download provenance xattrs.

use std::borrow::Cow;

pub(crate) fn is_bplist(bytes: &[u8]) -> bool {
    bytes.starts_with(b"bplist00")
}

pub(crate) fn is_xml_plist(bytes: &[u8]) -> bool {
    bytes.starts_with(b"<?xml") || bytes.windows(6).any(|w| w == b"<plist")
}

pub(crate) fn xml_strings(
    bytes: &[u8],
    max_items: usize,
    strict: bool,
    mut visit: impl FnMut(&str),
) -> Option<()> {
    let text = std::str::from_utf8(bytes).ok()?;
    let mut rest = text;
    let mut count = 0usize;
    while let Some(start) = rest.find("<string>") {
        let after = &rest[start + 8..];
        let Some(end) = after.find("</string>") else {
            return (!strict).then_some(());
        };
        let raw = &after[..end];
        let decoded: Cow<'_, str> = if raw.contains('&') {
            Cow::Owned(
                raw.replace("&amp;", "&")
                    .replace("&lt;", "<")
                    .replace("&gt;", ">")
                    .replace("&quot;", "\"")
                    .replace("&apos;", "'"),
            )
        } else {
            Cow::Borrowed(raw)
        };
        visit(&decoded);
        count += 1;
        rest = &after[end + 9..];
        if count >= max_items {
            break;
        }
    }
    Some(())
}

pub(crate) fn bplist_strings(
    bytes: &[u8],
    max_objects: usize,
    max_items: usize,
    max_str_bytes: usize,
    strict: bool,
    mut visit: impl FnMut(&[u8]),
) -> Option<()> {
    if bytes.len() < 8 + 32 || !is_bplist(bytes) {
        return None;
    }
    let trailer = &bytes[bytes.len() - 32..];
    let offset_size = trailer[6] as usize;
    let ref_size = trailer[7] as usize;
    let be = |s: &[u8]| s.iter().fold(0u64, |acc, &b| (acc << 8) | u64::from(b));
    let num_objects = be(&trailer[8..16]) as usize;
    let top = be(&trailer[16..24]) as usize;
    let table = be(&trailer[24..32]) as usize;
    let end_of_body = bytes.len() - 32;
    if !(1..=8).contains(&offset_size)
        || num_objects == 0
        || num_objects > max_objects
        || top >= num_objects
        || table >= end_of_body
        || num_objects.checked_mul(offset_size)? > end_of_body - table
    {
        return None;
    }
    let offset_of = |idx: usize| -> Option<usize> {
        if idx >= num_objects {
            return None;
        }
        let at = table + idx * offset_size;
        let off = be(&bytes[at..at + offset_size]) as usize;
        (off >= 8 && off < table).then_some(off)
    };
    let length = |at: usize, info: usize| -> Option<(usize, usize)> {
        if info != 0xF {
            return Some((info, at + 1));
        }
        let marker = *bytes.get(at + 1)?;
        if marker >> 4 != 0x1 {
            return None;
        }
        let n = 1usize << (marker & 0xF);
        if n > 8 {
            return None;
        }
        let value = be(bytes.get(at + 2..at + 2 + n)?) as usize;
        Some((value, at + 2 + n))
    };
    let mut utf8_buf = String::new();
    let mut decode_str = |off: usize, buf: &mut String| -> Option<bool> {
        let marker = *bytes.get(off)?;
        let (kind, info) = (marker >> 4, (marker & 0xF) as usize);
        let (count, start) = length(off, info)?;
        match kind {
            0x5 => {
                let end = start.checked_add(count)?;
                if end > table || count > max_str_bytes {
                    return None;
                }
                visit(&bytes[start..end]);
                Some(true)
            }
            0x6 => {
                let byte_len = count.checked_mul(2)?;
                let end = start.checked_add(byte_len)?;
                if end > table || count > max_str_bytes {
                    return None;
                }
                buf.clear();
                let iter = bytes[start..end]
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| u16::from_be_bytes(*c));
                for ch in char::decode_utf16(iter) {
                    let ch = ch.ok()?;
                    if buf.len() + ch.len_utf8() > max_str_bytes {
                        if strict {
                            return None;
                        }
                        break;
                    }
                    buf.push(ch);
                }
                visit(buf.as_bytes());
                Some(true)
            }
            _ => None,
        }
    };

    let root = offset_of(top)?;
    let marker = *bytes.get(root)?;
    match marker >> 4 {
        0x5 | 0x6 => {
            decode_str(root, &mut utf8_buf)?;
            Some(())
        }
        0xA => {
            if !(1..=8).contains(&ref_size) {
                return None;
            }
            let (count, start) = length(root, (marker & 0xF) as usize)?;
            let refs_bytes = count.checked_mul(ref_size)?;
            if count > max_items || start.checked_add(refs_bytes)? > table {
                return None;
            }
            for i in 0..count {
                let at = start + i * ref_size;
                let idx = be(&bytes[at..at + ref_size]) as usize;
                let ok = offset_of(idx).and_then(|off| decode_str(off, &mut utf8_buf));
                if ok.is_none() && strict {
                    return None;
                }
            }
            Some(())
        }
        _ => None,
    }
}
