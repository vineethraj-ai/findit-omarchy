//! `findit://` URL scheme parser and formatter (`engine/src/url.zig`).

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Search,
    Open,
    Settings,
    Reveal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Route<'a> {
    pub action: Action,
    pub value: &'a [u8],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    NotFinditScheme,
    UnknownAction,
    MissingValue,
    NotLocalPath,
    TooLong,
}

/// Parses `raw` into a route, writing the decoded value into `out`.
pub fn parse<'a>(raw: &[u8], out: &'a mut [u8]) -> Result<Route<'a>, Error> {
    let sep = raw
        .iter()
        .position(|&b| b == b':')
        .ok_or(Error::NotFinditScheme)?;
    if !raw[..sep].eq_ignore_ascii_case(b"findit") {
        return Err(Error::NotFinditScheme);
    }
    let mut rest = &raw[sep + 1..];
    while rest.first() == Some(&b'/') {
        rest = &rest[1..];
    }

    let q = rest.iter().position(|&b| b == b'?');
    let action_raw = match q {
        Some(at) => &rest[..at],
        None => rest,
    };
    let query = match q {
        Some(at) => &rest[at + 1..],
        None => b"",
    };

    if action_raw.is_empty() || action_raw.len() > 16 {
        return Err(Error::UnknownAction);
    }
    let mut abuf = [0u8; 16];
    for (i, &b) in action_raw.iter().enumerate() {
        abuf[i] = b.to_ascii_lowercase();
    }
    let action_s = &abuf[..action_raw.len()];

    if action_s == b"settings" {
        return Ok(Route {
            action: Action::Settings,
            value: &out[..0],
        });
    }

    if action_s == b"search" {
        let v = param(query, b"q", out)?;
        if v.is_empty() {
            return Err(Error::MissingValue);
        }
        return Ok(Route {
            action: Action::Search,
            value: v,
        });
    }

    if action_s == b"open" || action_s == b"reveal" {
        let is_open = action_s.len() == 4;
        let v = param(query, b"path", out)?;
        if v.is_empty() {
            return Err(Error::MissingValue);
        }
        return Ok(Route {
            action: if is_open {
                Action::Open
            } else {
                Action::Reveal
            },
            value: local_path(v)?,
        });
    }

    Err(Error::UnknownAction)
}

/// Builds `findit://search?q=`, `findit://open?path=`, or `findit://reveal?path=`.
/// Space is `%20`. `+` is `%2B`, never a stand-in for space.
pub fn format_link<'a>(action: Action, value: &[u8], out: &'a mut [u8]) -> Result<&'a [u8], Error> {
    if value.is_empty() {
        return Err(Error::MissingValue);
    }
    let prefix: &[u8] = match action {
        Action::Search => b"findit://search?q=",
        Action::Open => b"findit://open?path=",
        Action::Reveal => b"findit://reveal?path=",
        Action::Settings => return Err(Error::UnknownAction),
    };
    if prefix.len() > out.len() {
        return Err(Error::TooLong);
    }
    out[..prefix.len()].copy_from_slice(prefix);
    let enc_len = percent_encode(value, &mut out[prefix.len()..])?.len();
    Ok(&out[..prefix.len() + enc_len])
}

#[inline]
fn is_unreserved(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~')
}

fn percent_encode<'a>(s: &[u8], out: &'a mut [u8]) -> Result<&'a [u8], Error> {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut w = 0;
    for &b in s {
        if is_unreserved(b) {
            if w >= out.len() {
                return Err(Error::TooLong);
            }
            out[w] = b;
            w += 1;
        } else {
            if w + 3 > out.len() {
                return Err(Error::TooLong);
            }
            out[w] = b'%';
            out[w + 1] = HEX[(b >> 4) as usize];
            out[w + 2] = HEX[(b & 0x0f) as usize];
            w += 3;
        }
    }
    Ok(&out[..w])
}

fn param<'a>(query: &[u8], name: &[u8], out: &'a mut [u8]) -> Result<&'a [u8], Error> {
    for pair in query.split(|&b| b == b'&') {
        let Some(eq) = pair.iter().position(|&b| b == b'=') else {
            continue;
        };
        if !pair[..eq].eq_ignore_ascii_case(name) {
            continue;
        }
        return percent_decode(&pair[eq + 1..], out);
    }
    Ok(&out[..0])
}

#[inline]
fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode<'a>(s: &[u8], out: &'a mut [u8]) -> Result<&'a [u8], Error> {
    let mut w = 0;
    let mut i = 0;
    while i < s.len() {
        if w >= out.len() {
            return Err(Error::TooLong);
        }
        if s[i] == b'%'
            && i + 2 < s.len()
            && let (Some(hi), Some(lo)) = (hex_digit(s[i + 1]), hex_digit(s[i + 2]))
        {
            out[w] = hi * 16 + lo;
            w += 1;
            i += 3;
            continue;
        }
        out[w] = s[i];
        w += 1;
        i += 1;
    }
    Ok(&out[..w])
}

fn local_path(v: &[u8]) -> Result<&[u8], Error> {
    let mut p = v;
    if let Some(at) = p.windows(3).position(|w| w == b"://") {
        if !p[..at].eq_ignore_ascii_case(b"file") {
            return Err(Error::NotLocalPath);
        }
        p = &p[at + 3..];
        if !p.is_empty() && p[0] != b'/' {
            let slash = p
                .iter()
                .position(|&b| b == b'/')
                .ok_or(Error::NotLocalPath)?;
            if slash != 0 {
                return Err(Error::NotLocalPath);
            }
        }
    } else if let Some(at) = p.iter().position(|&b| b == b':') {
        let slash = p.iter().position(|&b| b == b'/');
        if slash.is_none() || at < slash.unwrap() {
            return Err(Error::NotLocalPath);
        }
    }
    if p.starts_with(b"//") {
        return Err(Error::NotLocalPath);
    }
    if p.is_empty() || p[0] != b'/' {
        return Err(Error::NotLocalPath);
    }
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_search() {
        let mut buf = [0u8; 1024];
        let r = parse(b"findit://search?q=ext:pdf%20tax", &mut buf).unwrap();
        assert_eq!(Action::Search, r.action);
        assert_eq!(b"ext:pdf tax", r.value);

        let r2 = parse(b"findit:search?q=budget", &mut buf).unwrap();
        assert_eq!(Action::Search, r2.action);
        assert_eq!(b"budget", r2.value);

        let r3 = parse(b"findit://search?q=r%C3%A9sum%C3%A9", &mut buf).unwrap();
        assert_eq!("résumé".as_bytes(), r3.value);

        let r4 = parse(b"findit://search?q=a%2520b", &mut buf).unwrap();
        assert_eq!(b"a%20b", r4.value);

        let r5 = parse(b"findit://search?q=a+b", &mut buf).unwrap();
        assert_eq!(b"a+b", r5.value);
    }

    #[test]
    fn url_settings_and_unknown_actions() {
        let mut buf = [0u8; 256];
        assert_eq!(
            Action::Settings,
            parse(b"findit://settings", &mut buf).unwrap().action
        );
        assert_eq!(
            Action::Settings,
            parse(b"findit://SETTINGS", &mut buf).unwrap().action
        );
        assert_eq!(
            Err(Error::UnknownAction),
            parse(b"findit://delete?path=/tmp", &mut buf)
        );
        assert_eq!(Err(Error::UnknownAction), parse(b"findit://", &mut buf));
        assert_eq!(
            Err(Error::NotFinditScheme),
            parse(b"https://findit/search?q=x", &mut buf)
        );
        assert_eq!(Err(Error::NotFinditScheme), parse(b"nonsense", &mut buf));
    }

    #[test]
    fn url_open_accepts_local_paths_only() {
        let mut buf = [0u8; 1024];
        let r = parse(b"findit://open?path=%2FUsers%2Fme%2Fa.md", &mut buf).unwrap();
        assert_eq!(Action::Open, r.action);
        assert_eq!(b"/Users/me/a.md", r.value);

        let f = parse(b"findit://open?path=file%3A%2F%2F%2Ftmp%2Fx", &mut buf).unwrap();
        assert_eq!(b"/tmp/x", f.value);

        assert_eq!(
            Err(Error::NotLocalPath),
            parse(
                b"findit://open?path=https%3A%2F%2Fevil.example%2Fx",
                &mut buf
            )
        );
        assert_eq!(
            Err(Error::NotLocalPath),
            parse(
                b"findit://open?path=http%3A%2F%2Fevil.example%2Fx",
                &mut buf
            )
        );
        assert_eq!(
            Err(Error::NotLocalPath),
            parse(b"findit://open?path=smb%3A%2F%2Fserver%2Fshare", &mut buf)
        );
        assert_eq!(
            Err(Error::NotLocalPath),
            parse(b"findit://open?path=javascript%3Aalert(1)", &mut buf)
        );
        assert_eq!(
            Err(Error::NotLocalPath),
            parse(b"findit://open?path=data%3Atext%2Fhtml%2Cx", &mut buf)
        );
        assert_eq!(
            Err(Error::NotLocalPath),
            parse(b"findit://open?path=%2F%2Fserver%2Fshare", &mut buf)
        );
        assert_eq!(
            Err(Error::NotLocalPath),
            parse(b"findit://open?path=relative%2Fx", &mut buf)
        );
        assert_eq!(Err(Error::MissingValue), parse(b"findit://open", &mut buf));

        let colon = parse(b"findit://open?path=%2Ftmp%2Fa%3Ab.txt", &mut buf).unwrap();
        assert_eq!(b"/tmp/a:b.txt", colon.value);
    }

    #[test]
    fn url_value_longer_than_buffer_is_refused_not_truncated() {
        let mut small = [0u8; 8];
        assert_eq!(
            Err(Error::TooLong),
            parse(b"findit://search?q=abcdefghijklmnop", &mut small)
        );
    }

    #[test]
    fn url_reveal_uses_same_local_path_rules_as_open() {
        let mut buf = [0u8; 1024];
        let r = parse(b"findit://reveal?path=%2FUsers%2Fme%2Fa.md", &mut buf).unwrap();
        assert_eq!(Action::Reveal, r.action);
        assert_eq!(b"/Users/me/a.md", r.value);
        assert_eq!(
            Err(Error::NotLocalPath),
            parse(
                b"findit://reveal?path=https%3A%2F%2Fevil.example%2Fx",
                &mut buf
            )
        );
        assert_eq!(
            Err(Error::NotLocalPath),
            parse(b"findit://reveal?path=relative%2Fx", &mut buf)
        );
        assert_eq!(
            Err(Error::MissingValue),
            parse(b"findit://reveal", &mut buf)
        );
    }

    #[test]
    fn url_format_link_uses_percent_20_never_plus() {
        let mut buf = [0u8; 256];
        let mut out = [0u8; 256];

        let s = format_link(Action::Search, b"ext:pdf tax", &mut buf)
            .unwrap()
            .to_vec();
        assert_eq!(b"findit://search?q=ext%3Apdf%20tax", s.as_slice());
        assert!(!s.contains(&b'+'));
        let sr = parse(&s, &mut out).unwrap();
        assert_eq!(Action::Search, sr.action);
        assert_eq!(b"ext:pdf tax", sr.value);

        let plus = format_link(Action::Search, b"a+b", &mut buf)
            .unwrap()
            .to_vec();
        assert_eq!(b"findit://search?q=a%2Bb", plus.as_slice());
        assert_eq!(b"a+b", parse(&plus, &mut out).unwrap().value);

        let p = format_link(Action::Open, b"/tmp/My File.txt", &mut buf)
            .unwrap()
            .to_vec();
        assert_eq!(b"findit://open?path=%2Ftmp%2FMy%20File.txt", p.as_slice());
        assert!(!p.contains(&b'+'));
        assert_eq!(b"/tmp/My File.txt", parse(&p, &mut out).unwrap().value);

        let rev = format_link(Action::Reveal, b"/tmp/a b", &mut buf)
            .unwrap()
            .to_vec();
        assert_eq!(b"findit://reveal?path=%2Ftmp%2Fa%20b", rev.as_slice());
        let rev_parsed = parse(&rev, &mut out).unwrap();
        assert_eq!(Action::Reveal, rev_parsed.action);
        assert_eq!(b"/tmp/a b", rev_parsed.value);

        assert_eq!(
            Err(Error::MissingValue),
            format_link(Action::Search, b"", &mut buf)
        );
        assert_eq!(
            Err(Error::UnknownAction),
            format_link(Action::Settings, b"x", &mut buf)
        );
    }
}
