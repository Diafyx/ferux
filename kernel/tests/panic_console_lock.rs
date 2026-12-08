//! Test kernel: a panic while the console lock is held still prints the
//! panic report, instead of waiting for the lock forever.
//!
//! The log formats each line twice: first for the serial port, then for the
//! console. The panic happens the second time, while the console lock is
//! held.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::fmt;
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicBool, Ordering};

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
    ferux_core::panic::report_and_halt(info, log::report_panic)
}
