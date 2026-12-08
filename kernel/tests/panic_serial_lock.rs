//! Test kernel: a panic while the serial lock is held still prints the panic
//! report, instead of waiting for the lock forever.
//!
//! The panic happens while a log line is formatted for the serial port,
//! which holds the serial lock.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::fmt;
use core::panic::PanicInfo;

use kernel::{info, log};

ferux_core::entry_point!(main);

/// Panics when it is formatted.
struct PanicOnDisplay;

impl fmt::Display for PanicOnDisplay {
    fn fmt(&self, _: &mut fmt::Formatter<'_>) -> fmt::Result {
        panic!("panic while the serial lock is held");
    }
}

fn main() -> ! {
    log::init();
    info!("{PanicOnDisplay}");
    unreachable!("the log line panics");
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, log::report_panic)
}
