//! Test kernel: `Target` refuses an access that the page tables allow.
//!
//! Limine's direct map is writable, and the code of the kernel can run. So
//! `write` and `run` must panic here before they use the memory. The panic
//! handler checks the first message, tries the second access, checks its
//! message too, then reports the result to QEMU.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::panic::PanicInfo;
use core::sync::atomic::{AtomicU32, Ordering};

use ferux_core::cpu::target::Target;
use ferux_core::cpu::{gdt, idt};
use ferux_core::qemu::{self, Outcome};
use kernel::log;

ferux_core::entry_point!(main);

/// How many panics there were.
static PANICS: AtomicU32 = AtomicU32::new(0);

fn main() -> ! {
    log::init();
    gdt::init().expect("the GDT is loaded only once, here");
    idt::init(log::report_breakpoint).expect("the IDT is loaded only once, here");

    // The kernel still uses Limine's page tables.
    Target::code().in_direct_map().write()
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    let count = PANICS.fetch_add(1, Ordering::Relaxed);
    match (count, info.message().as_str()) {
        // No report runs yet, so this can panic too.
        (0, Some("the target is writable")) => Target::code().run(),
        (1, Some("the target is executable")) => qemu::exit(Outcome::Success),
        _ => ferux_core::panic::report_and_halt(info, |token, info| {
            log::report_panic(token, info);
            qemu::exit(Outcome::Failure)
        }),
    }
}
