//! Test kernel: the kernel cannot run the code of a program.
//!
//! Needs a CPU with SMEP. Jumps to code of a program, in its address space. The
//! panic handler checks that the CPU reported a page fault with error code 0x11
//! (an instruction fetch from a page that is mapped) and the address in CR2,
//! then reports the result to QEMU.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::panic::PanicInfo;
use core::sync::atomic::{AtomicU64, Ordering};

use ferux_core::cpu::{gdt, idt};
use ferux_core::paging::user_space::{Access, UserSpace};
use ferux_core::qemu::{self, Outcome};
use ferux_core::{frames, paging};
use kernel::log;

ferux_core::entry_point!(main);

/// The code that the kernel tries to run.
const TARGET: u64 = 0x50_0000;

/// The address that the page fault report must have. 0 until the kernel uses it.
static ADDRESS: AtomicU64 = AtomicU64::new(0);

fn main() -> ! {
    log::init();
    gdt::init().expect("the GDT is loaded only once, here");
    idt::init(log::report_breakpoint).expect("the IDT is loaded only once, here");
    frames::init().expect("the memory map has usable memory");
    paging::init().expect("the page tables are switched only once, here");

    let mut space = UserSpace::new().expect("there is enough memory");
    space
        .map(TARGET, 1, Access::Executable)
        .expect("the page is free, and there is enough memory");
    // `ud2`. The kernel would stop there if the jump worked.
    space
        .fill(TARGET, &[0x0f, 0x0b])
        .expect("the program has a code page");

    ADDRESS.store(TARGET, Ordering::Relaxed);
    space.activate(|active| active.run(TARGET))
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, |token, info| {
        log::report_panic(token, info);
        let address = ADDRESS.load(Ordering::Relaxed);
        qemu::exit(
            if address != 0 && qemu::is_page_fault(info, 0x11, address) {
                Outcome::Success
            } else {
                Outcome::Failure
            },
        )
    })
}
