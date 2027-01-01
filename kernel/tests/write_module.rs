//! Test kernel: a module cannot be written.
//!
//! Switches to Ferux's own page tables, then writes to a file that Limine
//! loaded next to the kernel. The panic handler checks that the CPU reported a
//! page fault with error code 0x3 (a write to a page that is mapped) and the
//! address in CR2, then reports the result to QEMU.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::panic::PanicInfo;
use core::sync::atomic::{AtomicU64, Ordering};

use ferux_core::cpu::{gdt, idt};
use ferux_core::qemu::{self, Outcome};
use ferux_core::{boot, frames, paging};
use kernel::{info, log};

ferux_core::entry_point!(main);

/// The address that the page fault report must have. 0 until it is known.
static ADDRESS: AtomicU64 = AtomicU64::new(0);

fn main() -> ! {
    log::init();
    gdt::init().expect("the GDT is loaded only once, here");
    idt::init(log::report_breakpoint).expect("the IDT is loaded only once, here");
    frames::init().expect("the memory map has usable memory");
    paging::init().expect("the page tables are switched only once, here");

    let module = boot::modules()
        .expect("Limine loaded the modules as the protocol says")
        .find(|module| !module.contents.is_empty())
        .expect("one module is not empty");
    let address = module.contents.as_ptr() as u64;
    info!("module {}: {address:#x}", module.name);
    ADDRESS.store(address, Ordering::Relaxed);
    boot::write_to_module(&module)
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, |token, info| {
        log::report_panic(token, info);
        let address = ADDRESS.load(Ordering::Relaxed);
        qemu::exit(if qemu::is_page_fault(info, 0x3, address) {
            Outcome::Success
        } else {
            Outcome::Failure
        })
    })
}
