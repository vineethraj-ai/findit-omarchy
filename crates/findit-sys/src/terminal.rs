//! `pick_posix.zig` OS boundary. The CLI opens one picker per process.
//! Signal-visible restoration storage and an optional /dev/tty descriptor live
//! until process exit, so a signal on an engine thread cannot race their free.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

struct Saved {
    original: libc::termios,
    fd: RawFd,
    alt: bool,
    _tty: Option<File>,
}
static SAVED: OnceLock<Saved> = OnceLock::new();
static ACTIVE: AtomicBool = AtomicBool::new(false);

fn restore() {
    if ACTIVE.load(Ordering::Acquire)
        && let Some(saved) = SAVED.get()
    {
        if saved.alt {
            let bytes = b"\x1b[?25h\x1b[?1049l";
            // SAFETY: saved.fd remains live for the process lifetime; bytes is
            // a valid immutable buffer. Match the native best-effort write.
            unsafe {
                libc::write(saved.fd, bytes.as_ptr().cast(), bytes.len());
            }
        }
        // SAFETY: original is the immutable value returned by tcgetattr, and
        // the descriptor cannot close while a restoration handler uses it.
        unsafe {
            libc::tcsetattr(saved.fd, libc::TCSAFLUSH, &saved.original);
        }
        ACTIVE.store(false, Ordering::Release);
    }
}
extern "C" fn on_signal(_: libc::c_int) {
    restore();
    // SAFETY: matches the native signal handler: restore, then terminate without
    // Rust unwinding or destructors. No signal-visible storage is deallocated.
    unsafe { libc::_exit(1) }
}

#[derive(Debug)]
pub enum TerminalError {
    StderrNotTty,
    NoInputTty,
    NotATerminal,
    Io(io::Error),
}

pub struct Terminal {
    fd: RawFd,
}
impl Terminal {
    pub fn open(alt_screen: bool) -> Result<Self, TerminalError> {
        // SAFETY: isatty only observes the conventional standard descriptors.
        if unsafe { libc::isatty(libc::STDERR_FILENO) } != 1 {
            return Err(TerminalError::StderrNotTty);
        }
        // SAFETY: same descriptor observation as above.
        let tty = if unsafe { libc::isatty(libc::STDIN_FILENO) } == 1 {
            None
        } else {
            Some(
                OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open("/dev/tty")
                    .map_err(|_| TerminalError::NoInputTty)?,
            )
        };
        let fd = tty.as_ref().map_or(libc::STDIN_FILENO, AsRawFd::as_raw_fd);
        // SAFETY: termios is plain C data; tcgetattr initializes all fields used
        // below before the value is published or passed to tcsetattr.
        let mut original: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: original is writable termios storage and fd is live.
        if unsafe { libc::tcgetattr(fd, &mut original) } != 0 {
            return Err(TerminalError::NotATerminal);
        }
        let mut raw = original;
        // SAFETY: raw is fully initialized and exclusively borrowed here.
        unsafe {
            libc::cfmakeraw(&mut raw);
        }
        raw.c_cc[libc::VMIN] = 1;
        raw.c_cc[libc::VTIME] = 0;
        if SAVED
            .set(Saved {
                original,
                fd,
                alt: alt_screen,
                _tty: tty,
            })
            .is_err()
        {
            return Err(TerminalError::Io(io::Error::other(
                "picker already opened in this process",
            )));
        }
        // SAFETY: raw is initialized and fd is retained by standard input or
        // process-lifetime SAVED. The kernel copies the settings synchronously.
        if unsafe { libc::tcsetattr(fd, libc::TCSAFLUSH, &raw) } != 0 {
            return Err(TerminalError::NotATerminal);
        }
        ACTIVE.store(true, Ordering::Release);
        let terminal = Self { fd };
        // SAFETY: sigaction is plain C data. sigemptyset initializes the mask;
        // the handler has the required C ABI and touches only static storage.
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        action.sa_sigaction = on_signal as *const () as libc::sighandler_t;
        // SAFETY: action is writable and every signal number is valid. Like
        // native pick, these handlers remain installed until process exit.
        // SIGINT is included (L-04): raw mode clears ISIG, so a keyboard ^C is
        // a byte the picker reads, but an external `kill -INT` must restore
        // the terminal as SIGTERM/SIGHUP do instead of leaving it raw.
        let installed = unsafe {
            libc::sigemptyset(&mut action.sa_mask) == 0
                && libc::sigaction(libc::SIGTERM, &action, std::ptr::null_mut()) == 0
                && libc::sigaction(libc::SIGHUP, &action, std::ptr::null_mut()) == 0
                && libc::sigaction(libc::SIGINT, &action, std::ptr::null_mut()) == 0
        };
        if !installed {
            return Err(TerminalError::Io(io::Error::last_os_error()));
        }
        Ok(terminal)
    }

    pub fn pending(&self, milliseconds: i32) -> bool {
        let mut fd = libc::pollfd {
            fd: self.fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: fd is one writable pollfd entry; its descriptor stays live.
        unsafe { libc::poll(&mut fd, 1, milliseconds) > 0 && fd.revents & libc::POLLIN != 0 }
    }

    pub fn read_byte(&self) -> io::Result<Option<u8>> {
        let mut byte = 0u8;
        // SAFETY: byte is writable for one byte and self retains the descriptor.
        let n = unsafe { libc::read(self.fd, (&mut byte as *mut u8).cast(), 1) };
        if n < 0 {
            Err(io::Error::last_os_error())
        } else if n == 0 {
            Ok(None)
        } else {
            Ok(Some(byte))
        }
    }

    pub fn size(&self) -> (usize, usize) {
        // SAFETY: winsize is plain C data; ioctl copies at most that structure
        // for TIOCGWINSZ. The conventional stderr descriptor is only observed.
        let mut size: libc::winsize = unsafe { std::mem::zeroed() };
        // SAFETY: size points to valid writable winsize storage.
        if unsafe { libc::ioctl(libc::STDERR_FILENO, libc::TIOCGWINSZ, &mut size) } == 0
            && size.ws_row > 0
            && size.ws_col > 0
        {
            (usize::from(size.ws_row), usize::from(size.ws_col))
        } else {
            (24, 80)
        }
    }
}
impl Drop for Terminal {
    fn drop(&mut self) {
        restore();
    }
}
