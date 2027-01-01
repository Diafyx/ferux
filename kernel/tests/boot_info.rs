//! Test kernel: the boot information is complete, and is in the kernel image.
//!
//! The entry point copies what the bootloader reported, because Ferux reuses
//! the memory that the bootloader's data is in. Checks the copies. Logs each
//! check, then reports the result to QEMU.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::panic::PanicInfo;

use ferux_core::boot::{self, MemoryKind};
use ferux_core::qemu::{self, Outcome};
use kernel::{error, info, log};

ferux_core::entry_point!(main);

fn main() -> ! {
    let outputs = log::init();
    let bootloader = boot::bootloader_info().expect("Limine reports its name and version");
    let regions = boot::memory_map().expect("Limine provides a memory map");
    let direct_map = boot::hhdm_offset().expect("Limine provides a direct map");
    info!("{} {}", bootloader.name, bootloader.version);
    info!("{} regions", regions.clone().count());
    info!("direct map: {direct_map:#x}");

    let image = boot::kernel_image();
    let in_image = |text: &str| {
        let bytes = text.as_bytes().as_ptr_range();
        image.start <= bytes.start as u64 && bytes.end as u64 <= image.end
    };
    let has = |kind| regions.clone().any(|region| region.kind == kind);
    let checks = [
        ("the bootloader is Limine", bootloader.name == "Limine"),
        (
            "the version starts with a digit",
            bootloader.version.starts_with(|c: char| c.is_ascii_digit()),
        ),
        (
            "the name and the version are in the kernel image",
            in_image(bootloader.name) && in_image(bootloader.version),
        ),
        (
            "the direct map starts at a page in the higher half",
            direct_map >= 0xffff_8000_0000_0000 && direct_map.is_multiple_of(4096),
        ),
        (
            "the kernel image is where Limine reports it",
            boot::executable_address().is_some_and(|loaded| loaded.virtual_base == image.start),
        ),
        (
            "the memory map has usable and reclaimable memory",
            has(MemoryKind::Usable) && has(MemoryKind::BootloaderReclaimable),
        ),
        (
            "the memory map is sorted by address",
            regions.clone().is_sorted_by_key(|region| region.base),
        ),
        (
            "no region of the memory map is empty",
            regions.clone().all(|region| region.length > 0),
        ),
        (
            "there are no modules",
            boot::modules().is_ok_and(|mut modules| modules.next().is_none()),
        ),
        ("the log has the framebuffer", outputs.screen.is_some()),
        (
            "the framebuffer is handed out only once",
            boot::take_framebuffer().is_none(),
        ),
    ];

    let mut passed = true;
    for (check, ok) in checks {
        if ok {
            info!("ok: {check}");
        } else {
            error!("failed: {check}");
            passed = false;
        }
    }
    qemu::exit(if passed {
        Outcome::Success
    } else {
        Outcome::Failure
    })
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, |token, info| {
        log::report_panic(token, info);
        qemu::exit(Outcome::Failure)
    })
}
