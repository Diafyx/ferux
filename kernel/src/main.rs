//! The Ferux kernel.
//!
//! Limine loads the kernel and starts it at the entry point that
//! [`ferux_core::entry_point!`] defines. The kernel then sets up the serial
//! port, logs what the bootloader reports, and halts.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

mod log;

use core::panic::PanicInfo;

use ferux_core::boot::{self, MemoryKind};
use ferux_core::cpu;

use crate::log::{debug, error, info, warning};

ferux_core::entry_point!(kernel_main);

fn kernel_main() -> ! {
    if !log::init() {
        // Without a serial port there is no output yet.
        cpu::halt_forever();
    }
    info!("Ferux {} booting", env!("CARGO_PKG_VERSION"));
    info!("Limine base revision {}", boot::base_revision());

    match boot::bootloader_info() {
        Some(bootloader) => info!("Bootloader: {} {}", bootloader.name, bootloader.version),
        None => warning!("The bootloader did not report its name and version"),
    }

    match boot::memory_map() {
        Some(regions) => {
            let mut count = 0;
            let mut usable = 0;
            for region in regions {
                debug!(
                    "Memory {:#018x} - {:#018x} {:?}",
                    region.base,
                    region.base.saturating_add(region.length),
                    region.kind
                );
                count += 1;
                if region.kind == MemoryKind::Usable {
                    usable += region.length;
                }
            }
            info!(
                "Memory map: {count} regions, {} MiB usable",
                usable / (1024 * 1024)
            );
        }
        None => error!("The bootloader did not provide a memory map"),
    }

    info!("Nothing more to do yet. Halting.");
    cpu::halt_forever()
}

/// Stops the CPU core when the kernel panics.
#[panic_handler]
fn panic(_info: &PanicInfo<'_>) -> ! {
    cpu::halt_forever()
}
