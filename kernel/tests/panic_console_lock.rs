//! Test kernel: a panic while the console lock is held still prints the
//! panic report, instead of waiting for the lock forever.
//!
//! The log formats each line twice: first for the serial port, then for the
//! console. The panic happens the second time, while the console lock is
//! held.
//!
//! The report also goes to the serial port first. The panic handler sends one
//! more line there after the report, so `cargo xtask test` sees that writing
//! to the screen has finished too.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::fmt;
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicBool, Ordering};

use ferux_core::serial::COM1;
use kernel::{info, log};

ferux_core::entry_point!(main);

/// Shows "shown on serial" the first time it is formatted, and panics the
/// second time.
struct PanicOnSecondDisplay;

static SHOWN: AtomicBool = AtomicBool::new(false);

impl fmt::Display for PanicOnSecondDisplay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if SHOWN.swap(true, Ordering::Relaxed) {
            panic!("panic while the console lock is held");
        }
        f.write_str("shown on serial")
    }
}

fn main() -> ! {
    let outputs = log::init();
    if outputs.screen.is_none() {
        panic!("no screen, so the console lock cannot be tested");
    }
    info!("{PanicOnSecondDisplay}");
    unreachable!("the log line panics");
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, |token, info| {
        log::report_panic(token, info);
        COM1.write_fmt_in_panic(token, format_args!("the report is finished\n"));
    })
}
