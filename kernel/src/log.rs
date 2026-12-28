//! The kernel log. Messages go to the serial port and to the screen, one line
//! each, with their level in front:
//!
//! ```text
//! [INFO ] Ferux 0.3.0 booting
//! ```

use core::fmt::{self, Write};
use core::panic::{Location, PanicInfo};

use ferux_core::boot;
use ferux_core::cpu::idt::Frame;
use ferux_core::framebuffer::Format;
use ferux_core::panic::PanicToken;
use ferux_core::serial::COM1;
use ferux_core::sync::{PanicLock, SetOnce};
use ferux_core::thread;

use crate::console::{self, Console};

/// The console on the screen, once [`init`] has set it up.
static CONSOLE: PanicLock<SetOnce<Option<Console<'static>>>> = PanicLock::new(SetOnce::new(None));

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
        // The framebuffer is handed out only once, so `CONSOLE` is not set.
        let _ = CONSOLE.lock().set(|slot| *slot = Some(console));
        size
    });
    Outputs { serial, screen }
}

/// Writes one message. Use the macros [`error!`](crate::error),
/// [`warning!`](crate::warning), [`info!`](crate::info) and
/// [`debug!`](crate::debug) instead of calling this directly.
///
/// Afterwards, this lets the next thread run, if the code may wait. So a thread
/// that writes many lines does not stop the others, also when hardly any timer
/// interrupt arrives. That happens in QEMU without hardware acceleration.
///
/// The `Display` code of a value in the message must not log. The output is
/// locked while it runs, so the CPU core would wait forever.
pub fn write(level: Level, args: fmt::Arguments<'_>) {
    let label = level.label();
    COM1.write_fmt(format_args!("[{label}] {args}\n"));
    if let Some(mut console) = CONSOLE.lock().get().and_then(Option::as_ref) {
        // Writing to the console cannot fail.
        let _ = console.write_fmt(format_args!("[{label}] {args}\n"));
    }
    // Not in a handler, and not while the caller holds a lock. Host builds have no
    // threads.
    #[cfg(target_os = "none")]
    if ferux_core::cpu::may_wait() {
        thread::yield_now();
    }
}

/// Writes the report for a panic to the serial port and, in red, to the
/// screen. The kernel's panic handler passes this function to
/// [`ferux_core::panic::report_and_halt`].
///
/// The report starts on a new line, because the panic may have stopped a
/// line in the middle. It looks like this:
///
/// ```text
/// KERNEL PANIC: attempt to divide by zero
///   at kernel/src/main.rs:42:13
///   in thread 0 "main"
/// ```
///
/// The last line is missing if the kernel has not started threads yet.
pub fn report_panic(token: &mut PanicToken, info: &PanicInfo<'_>) {
    let report = Report {
        message: info.message(),
        location: info.location(),
        thread: thread::current(),
    };
    // Serial first: it is the simpler output, so the report most likely gets
    // out there even if drawing on the screen fails.
    COM1.write_fmt_in_panic(token, format_args!("\n{report}"));
    if let Some(mut console) = CONSOLE.get_in_panic(token).get().and_then(Option::as_ref) {
        console.set_color(console::RED);
        let _ = write!(console, "\n{report}");
    }
}

/// Logs a breakpoint (`int3`). The kernel passes this function to
/// [`ferux_core::cpu::idt::init`]. The code continues after the breakpoint.
pub fn report_breakpoint(frame: &Frame) {
    crate::info!("Breakpoint, continuing at RIP={:#018x}", frame.rip);
}

/// A panic report: the message, where the panic happened, and in which thread.
struct Report<'a, M, T> {
    message: M,
    location: Option<&'a Location<'a>>,
    thread: Option<T>,
}

impl<M: fmt::Display, T: fmt::Display> fmt::Display for Report<'_, M, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "KERNEL PANIC: {}", self.message)?;
        match self.location {
            Some(location) => writeln!(
                f,
                "  at {}:{}:{}",
                location.file(),
                location.line(),
                location.column()
            )?,
            None => writeln!(f, "  at an unknown location")?,
        }
        if let Some(thread) = &self.thread {
            writeln!(f, "  in thread {thread}")?;
        }
        Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_shows_the_message_the_location_and_the_thread() {
        let location = Location::caller();
        let report = Report {
            message: "attempt to divide by zero",
            location: Some(location),
            thread: Some("3 \"worker\""),
        };
        let expected = format!(
            "KERNEL PANIC: attempt to divide by zero\n  at {}:{}:{}\n  in thread 3 \"worker\"\n",
            location.file(),
            location.line(),
            location.column()
        );
        assert_eq!(report.to_string(), expected);
    }

    #[test]
    fn report_without_a_location_says_so() {
        let report = Report {
            message: "oops",
            location: None,
            thread: None::<&str>,
        };
        assert_eq!(
            report.to_string(),
            "KERNEL PANIC: oops\n  at an unknown location\n"
        );
    }
}
