//! Test kernel: a panic prints the panic report.
//!
//! `cargo xtask test` checks that the serial output has the report with the
//! message and the location.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::panic::PanicInfo;

use kernel::log;

ferux_core::entry_point!(main);

fn main() -> ! {
    log::init();
    panic!("test panic {}", 42);
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, log::report_panic)
}
