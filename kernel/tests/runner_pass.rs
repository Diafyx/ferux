//! Test kernel: reports success to QEMU. `cargo xtask test` checks that QEMU
//! exits with the success status, so the runner can tell a passing test
//! kernel from a failing one.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::panic::PanicInfo;

use ferux_core::qemu::{self, Outcome};
use kernel::{info, log};

ferux_core::entry_point!(main);

fn main() -> ! {
    log::init();
    info!("Reporting success");
    qemu::exit(Outcome::Success)
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, |token, info| {
        log::report_panic(token, info);
        qemu::exit(Outcome::Failure)
    })
}
