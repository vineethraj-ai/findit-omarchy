//! Termination signals for index writer processes (M2-104).
//!
//! The default action of SIGINT/SIGTERM/SIGHUP ends a process wherever it is,
//! including halfway through writing a snapshot temporary. A writer instead
//! blocks those signals and receives them on one thread with `sigwait`, which
//! can wait for the write to finish before exiting. No async-signal handler
//! runs, so the callback may take locks and touch the file system.
use std::io;

/// The signals [`on_termination`] takes over.
pub const TERMINATION_SIGNALS: [i32; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];

/// Blocks [`TERMINATION_SIGNALS`] in the calling thread and starts a thread that
/// waits for the first of them, runs `handler(signal)`, and then exits the
/// process with status `128 + signal`.
///
/// Call it before the process starts any other thread: threads inherit the
/// signal mask, and a thread that does not block a signal would still receive
/// its default action. Child processes started with `std::process::Command`
/// get an empty mask again.
pub fn on_termination<F>(handler: F) -> io::Result<()>
where
    F: FnOnce(i32) + Send + 'static,
{
    // SAFETY: an all-zero sigset_t is valid storage that sigemptyset initializes.
    let mut set: libc::sigset_t = unsafe { std::mem::zeroed() };
    // SAFETY: `set` is valid, exclusively borrowed storage for the calls below.
    unsafe {
        libc::sigemptyset(&mut set);
        for signal in TERMINATION_SIGNALS {
            libc::sigaddset(&mut set, signal);
        }
    }
    // SAFETY: `set` is initialized; a null old-mask pointer is allowed.
    let rc = unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()) };
    if rc != 0 {
        return Err(io::Error::from_raw_os_error(rc));
    }
    std::thread::Builder::new()
        .name("findit-signals".into())
        .spawn(move || {
            let mut signal: libc::c_int = 0;
            loop {
                // SAFETY: `set` lives in this closure and `signal` is a valid out-pointer.
                let rc = unsafe { libc::sigwait(&set, &mut signal) };
                if rc == 0 {
                    break;
                }
                if rc != libc::EINTR {
                    // Cannot wait: restore the default action for every thread.
                    // SAFETY: `set` is initialized; a null old-mask pointer is allowed.
                    unsafe { libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut()) };
                    return;
                }
            }
            handler(signal);
            std::process::exit(128 + signal);
        })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn termination_signals_are_the_interactive_and_service_stops() {
        assert_eq!(
            super::TERMINATION_SIGNALS,
            [libc::SIGINT, libc::SIGTERM, libc::SIGHUP]
        );
    }
}
