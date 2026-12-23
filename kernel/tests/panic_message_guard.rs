//! Test kernel: a panic message that owns a lock guard is reported.
//!
//! Turns interrupts on, takes a lock, and panics with a message that owns the
//! guard. The panic handler changes the locked value before it prints the
//! report. The message then reads the value through the old guard and drops
//! the guard, which must not turn interrupts back on during the report.
//! `cargo xtask test` checks the message, and that it was formatted twice:
//! once for the serial port and once for the screen.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::cell::Cell;
use core::fmt;
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicU32, Ordering};

use ferux_core::cpu::{self, gdt, idt};
use ferux_core::serial::COM1;
use ferux_core::sync::{PanicLock, PanicLockGuard};
use kernel::log;

ferux_core::entry_point!(main);

static VALUE: PanicLock<AtomicU32> = PanicLock::new(AtomicU32::new(1));

/// How often the message was formatted.
static FORMATTED: AtomicU32 = AtomicU32::new(0);

/// Shows the value of the guard, then drops the guard and shows whether
/// interrupts are on.
struct Message(Cell<Option<PanicLockGuard<'static, AtomicU32>>>);

impl fmt::Display for Message {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The report formats the message once for each output.
        FORMATTED.fetch_add(1, Ordering::Relaxed);
        let Some(guard) = self.0.take() else {
            return f.write_str("the guard is gone");
        };
        write!(f, "value {}", guard.load(Ordering::Relaxed))?;
        drop(guard);
        write!(f, ", interrupts on: {}", cpu::interrupts_enabled())
    }
}

fn main() -> ! {
    log::init();
    gdt::init().expect("the GDT is loaded only once, here");
    idt::init(log::report_breakpoint).expect("the IDT is loaded only once, here");
    cpu::enable_interrupts().expect("the IDT is loaded and no lock is held");
    let message = Message(Cell::new(Some(VALUE.lock())));
    panic!("{message}");
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, |token, info| {
        VALUE.get_in_panic(token).store(2, Ordering::Relaxed);
        log::report_panic(token, info);
        let count = FORMATTED.load(Ordering::Relaxed);
        COM1.write_fmt_in_panic(token, format_args!("the message was shown {count} times\n"));
    })
}
