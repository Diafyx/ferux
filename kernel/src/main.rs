//! The Ferux kernel.
//!
//! The kernel does not boot yet. The boot entry point is added with the
//! Limine boot protocol.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::panic::PanicInfo;

/// Stops the CPU core when the kernel panics.
#[panic_handler]
fn panic(_info: &PanicInfo<'_>) -> ! {
    loop {
        core::hint::spin_loop();
    }
}
