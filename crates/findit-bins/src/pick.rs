//! Byte-for-byte terminal presentation and key semantics from pick_posix.zig.
use findit_engine::{engine::Engine, search::SearchResult};
use findit_sys::terminal::Terminal;
use std::io::{self, Write};
use std::os::unix::ffi::OsStringExt;

enum Key {
    Char([u8; 4], usize),
    Enter,
    Esc,
    Backspace,
    Clear,
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
    Ignore,
}
fn key(terminal: &Terminal) -> io::Result<Key> {
    let byte = match terminal.read_byte() {
        Ok(Some(byte)) => byte,
        Ok(None) => return Ok(Key::Esc),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(Key::Ignore),
        Err(error) => return Err(error),
    };
    Ok(match byte {
        b'\r' | b'\n' => Key::Enter,
        0x7f | 0x08 => Key::Backspace,
        0x15 => Key::Clear,
        0x03 | 0x07 => Key::Esc,
        0x10 | 0x0b => Key::Up,
        0x0e => Key::Down,
        0x1b => {
            if !terminal.pending(40) {
                return Ok(Key::Esc);
            }
            if !matches!(terminal.read_byte()?, Some(b'[' | b'O')) {
                return Ok(Key::Esc);
            }
            let mut sequence = [0; 8];
            let mut n = 0;
            while n < sequence.len() && terminal.pending(40) {
                let Some(byte) = terminal.read_byte()? else {
                    break;
                };
                sequence[n] = byte;
                n += 1;
                if (0x40..=0x7e).contains(&byte) {
                    break;
                }
            }
            match &sequence[..n] {
                b"A" => Key::Up,
                b"B" => Key::Down,
                b"H" | b"1~" => Key::Home,
                b"F" | b"4~" => Key::End,
                b"5~" => Key::PageUp,
                b"6~" => Key::PageDown,
                _ => Key::Ignore,
            }
        }
        0..=0x1f => Key::Ignore,
        _ => {
            let n = match byte {
                0x20..=0x7e => 1,
                0xc2..=0xdf => 2,
                0xe0..=0xef => 3,
                0xf0..=0xf4 => 4,
                _ => return Ok(Key::Ignore),
            };
            let mut bytes = [0; 4];
            bytes[0] = byte;
            for slot in &mut bytes[1..n] {
                if !terminal.pending(100) {
                    return Ok(Key::Ignore);
                }
                let Some(byte) = terminal.read_byte()? else {
                    return Ok(Key::Ignore);
                };
                *slot = byte;
            }
            Key::Char(bytes, n)
        }
    })
}
fn clip(path: &[u8], max: usize) -> (&[u8], bool) {
    if path.len() <= max {
        return (path, false);
    }
    if max < 4 {
        return (&path[..0], true);
    }
    let mut end = max - 3;
    while end > 0 && path[end] & 0xc0 == 0x80 {
        end -= 1;
    }
    (&path[..end], true)
}
fn draw(
    frame: &mut Vec<u8>,
    result: &SearchResult,
    query: &[u8],
    selected: usize,
    top: &mut usize,
    home: &[u8],
    terminal: &Terminal,
) -> io::Result<()> {
    let (height, width) = terminal.size();
    let rows = if height >= 3 { height - 2 } else { 1 };
    if selected < *top {
        *top = selected;
    }
    if selected >= *top + rows {
        *top = selected + 1 - rows;
    }
    frame.clear();
    frame.extend_from_slice(b"\x1b[H\x1b[2J\x1b[1m>\x1b[0m ");
    frame.extend_from_slice(query);
    frame.extend_from_slice(b"\r\n");
    for i in *top..result.items.len().min(*top + rows) {
        let mut path = result.path(i);
        let tilde = !home.is_empty()
            && path.starts_with(home)
            && (path.len() == home.len() || path.get(home.len()) == Some(&b'/'));
        if tilde {
            path = &path[home.len()..];
        }
        let available = if width > 3 { width - 3 } else { 1 };
        let (path, ellipsis) = clip(path, available - usize::from(tilde));
        frame.extend_from_slice(if i == selected { b"\x1b[7m> " } else { b"  " });
        if tilde {
            frame.push(b'~');
        }
        frame.extend_from_slice(path);
        if ellipsis {
            frame.extend_from_slice("…".as_bytes());
        }
        if i == selected {
            frame.extend_from_slice(b"\x1b[0m");
        }
        frame.extend_from_slice(b"\r\n");
    }
    write!(
        frame,
        "\x1b[{height};1H\x1b[2m{} hits · ↑↓ move · Enter select · Esc cancel\x1b[0m\x1b[1;{}H",
        result.items.len(),
        3 + query.len()
    )?;
    io::stderr().write_all(frame)
}
pub fn run(engine: &Engine, initial: &[u8], terminal: &Terminal) -> io::Result<Option<Vec<u8>>> {
    io::stderr().write_all(b"\x1b[?1049h\x1b[?25h")?;
    let home = std::env::var_os("HOME")
        .map(OsStringExt::into_vec)
        .unwrap_or_default();
    let mut query = initial.to_vec();
    let mut result = engine.query(&query);
    let (mut selected, mut top) = (0usize, 0usize);
    let mut frame = Vec::new();
    loop {
        draw(
            &mut frame, &result, &query, selected, &mut top, &home, terminal,
        )?;
        let key = key(terminal)?;
        let height = terminal.size().0;
        let rows = if height >= 3 { height - 2 } else { 1 };
        let changed = match key {
            Key::Enter => {
                return Ok(if result.items.is_empty() {
                    None
                } else {
                    Some(result.path(selected).to_vec())
                });
            }
            Key::Esc => return Ok(None),
            Key::Char(bytes, n) => {
                query.extend_from_slice(&bytes[..n]);
                true
            }
            Key::Backspace => {
                if query.is_empty() {
                    continue;
                }
                let mut end = query.len() - 1;
                while end > 0 && query[end] & 0xc0 == 0x80 {
                    end -= 1;
                }
                query.truncate(end);
                true
            }
            Key::Clear => {
                if query.is_empty() {
                    continue;
                }
                query.clear();
                true
            }
            Key::Up => {
                selected = selected.saturating_sub(1);
                false
            }
            Key::Down => {
                if selected + 1 < result.items.len() {
                    selected += 1;
                }
                false
            }
            Key::PageUp => {
                selected = selected.saturating_sub(rows);
                false
            }
            Key::PageDown => {
                if !result.items.is_empty() {
                    selected = (selected + rows).min(result.items.len() - 1);
                }
                false
            }
            Key::Home => {
                selected = 0;
                false
            }
            Key::End => {
                if !result.items.is_empty() {
                    selected = result.items.len() - 1;
                }
                false
            }
            Key::Ignore => false,
        };
        if changed {
            selected = 0;
            result = engine.query(&query);
        }
    }
}
