//! Test kernel: memory in the direct map cannot be run as code.
//!
//! Switches to Ferux's own page tables, then jumps to a frame from the frame
//! allocator. The panic handler checks that the CPU reported a page fault
//! with error code 0x11 (an instruction fetch from a page that is mapped) and
//! the address in CR2 and RIP, then reports the result to QEMU.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::panic::PanicInfo;
use core::sync::atomic::{AtomicU64, Ordering};

use ferux_core::cpu::target::Target;
use ferux_core::cpu::{gdt, idt};
use ferux_core::qemu::{self, Outcome};
use ferux_core::{frames, paging};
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

    let target = Target::frame();
    info!("target: {:#x}", target.address());
    ADDRESS.store(target.address(), Ordering::Relaxed);
    target.run()
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, |token, info| {
        log::report_panic(token, info);
        let address = ADDRESS.load(Ordering::Relaxed);
        qemu::exit(if qemu::is_page_fault(info, 0x11, address) {
            Outcome::Success
        } else {
            Outcome::Failure
        })
    })
}
