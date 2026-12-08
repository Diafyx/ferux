//! The kernel log. Messages go to the serial port and to the screen, one line
//! each, with their level in front:
//!
//! ```text
//! [INFO ] Ferux 0.0.0 booting
//! ```

use core::fmt::{self, Write};

use ferux_core::boot;
use ferux_core::framebuffer::Format;
use ferux_core::serial::COM1;
use ferux_core::sync::SpinLock;

use crate::console::Console;

/// The console on the screen, once [`init`] has set it up.
static CONSOLE: SpinLock<Option<Console<'static>>> = SpinLock::new(None);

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

/// The outputs that [`init`] found.
pub struct Outputs {
    /// Whether the serial port works.
    pub serial: bool,
    /// The framebuffer format, and the console size in columns and rows, if
    /// the log is shown on the screen.
    pub screen: Option<(Format, usize, usize)>,
}

/// Sets up the serial port and the screen for the log. Messages go to the
/// outputs that work and are dropped if there are none.
pub fn init() -> Outputs {
    let serial = COM1.init().is_ok();
    if serial {
        // Start on a new line. The bootloader's output may end without one.
        COM1.write_str("\n");
    }
    let screen = boot::take_framebuffer().map(|framebuffer| {
        let console = Console::new(framebuffer.buffer, framebuffer.format);
        let size = (framebuffer.format, console.columns(), console.rows());
        *CONSOLE.lock() = Some(console);
        size
    });
    Outputs { serial, screen }
}

/// Writes one message. Use the macros [`error!`](crate::error),
/// [`warning!`](crate::warning), [`info!`](crate::info) and
/// [`debug!`](crate::debug) instead of calling this directly.
pub fn write(level: Level, args: fmt::Arguments<'_>) {
    let label = level.label();
    COM1.write_fmt(format_args!("[{label}] {args}\n"));
    if let Some(console) = CONSOLE.lock().as_mut() {
        // Writing to the console cannot fail.
        let _ = console.write_fmt(format_args!("[{label}] {args}\n"));
    }
}

/// Logs a message at the [`Level::Error`] level.
#[macro_export]
macro_rules! error {
    ($($arg:tt)*) => { $crate::log::write($crate::log::Level::Error, format_args!($($arg)*)) };
}

/// Logs a message at the [`Level::Warn`] level.
#[macro_export]
macro_rules! warning {
    ($($arg:tt)*) => { $crate::log::write($crate::log::Level::Warn, format_args!($($arg)*)) };
}

/// Logs a message at the [`Level::Info`] level.
#[macro_export]
macro_rules! info {
    ($($arg:tt)*) => { $crate::log::write($crate::log::Level::Info, format_args!($($arg)*)) };
}

/// Logs a message at the [`Level::Debug`] level.
#[macro_export]
macro_rules! debug {
    ($($arg:tt)*) => { $crate::log::write($crate::log::Level::Debug, format_args!($($arg)*)) };
}
