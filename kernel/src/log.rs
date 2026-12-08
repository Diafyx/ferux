//! The kernel log. Messages go to the serial port, one line each, with their
//! level in front:
//!
//! ```text
//! [INFO ] Ferux 0.0.0 booting
//! ```

use core::fmt;

use ferux_core::serial::COM1;

/// How important a message is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    /// Something failed.
    Error,
    /// Something unexpected happened, but the kernel continues.
    Warn,
    /// Normal progress.
    Info,
    /// Details for finding problems.
    Debug,
}

impl Level {
    fn label(self) -> &'static str {
        match self {
            Self::Error => "ERROR",
            Self::Warn => "WARN ",
            Self::Info => "INFO ",
            Self::Debug => "DEBUG",
        }
    }
}

/// Sets up the serial port for the log. Until it succeeds, messages are
/// dropped. Returns `false` if there is no serial port.
pub fn init() -> bool {
    if COM1.init().is_err() {
        return false;
    }
    // Start on a new line. The bootloader's output may end without one.
    COM1.write_str("\n");
    true
}

/// Writes one message. Use the macros [`error!`], [`warning!`], [`info!`] and
/// [`debug!`] instead of calling this directly.
pub fn write(level: Level, args: fmt::Arguments<'_>) {
    COM1.write_fmt(format_args!("[{}] {}\n", level.label(), args));
}

macro_rules! error {
    ($($arg:tt)*) => { $crate::log::write($crate::log::Level::Error, format_args!($($arg)*)) };
}

macro_rules! warning {
    ($($arg:tt)*) => { $crate::log::write($crate::log::Level::Warn, format_args!($($arg)*)) };
}

macro_rules! info {
    ($($arg:tt)*) => { $crate::log::write($crate::log::Level::Info, format_args!($($arg)*)) };
}

macro_rules! debug {
    ($($arg:tt)*) => { $crate::log::write($crate::log::Level::Debug, format_args!($($arg)*)) };
}

pub(crate) use {debug, error, info, warning};
