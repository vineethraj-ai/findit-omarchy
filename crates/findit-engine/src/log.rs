//! Process-wide log callback (`engine/src/log.zig`). The C ABI's
//! `findit_set_log_cb` installs a sink; without one, log lines are dropped,
//! exactly like Zig. The registry lock is released before the sink runs, so a
//! sink may re-register (`log.zig:17-28`).

use std::sync::{Arc, LazyLock, Mutex};

/// `findit_log_level_t`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum Level {
    Error = 0,
    Warn = 1,
    Info = 2,
    Debug = 3,
}

pub type Sink = Box<dyn Fn(Level, &str) + Send + Sync>;

static SINK: LazyLock<Mutex<Option<Arc<Sink>>>> = LazyLock::new(|| Mutex::new(None));

/// Installs (or clears with `None`) the process-wide sink.
pub fn set_sink(sink: Option<Sink>) {
    if let Ok(mut g) = SINK.lock() {
        *g = sink.map(Arc::new);
    }
}

/// Emits one line, formatting only when a sink exists. The FFI sink truncates bytes.
pub fn log(level: Level, msg: std::fmt::Arguments<'_>) {
    let target = match SINK.lock() {
        Ok(g) => g.clone(),
        Err(_) => None,
    };
    if let Some(f) = target {
        if let Some(literal) = msg.as_str() {
            f(level, literal);
        } else {
            f(level, &msg.to_string());
        }
    }
}

#[macro_export]
macro_rules! log_err {
    ($($arg:tt)*) => { $crate::log::log($crate::log::Level::Error, format_args!($($arg)*)) };
}
#[macro_export]
macro_rules! log_warn {
    ($($arg:tt)*) => { $crate::log::log($crate::log::Level::Warn, format_args!($($arg)*)) };
}
#[macro_export]
macro_rules! log_info {
    ($($arg:tt)*) => { $crate::log::log($crate::log::Level::Info, format_args!($($arg)*)) };
}
#[macro_export]
macro_rules! log_debug {
    ($($arg:tt)*) => { $crate::log::log($crate::log::Level::Debug, format_args!($($arg)*)) };
}
