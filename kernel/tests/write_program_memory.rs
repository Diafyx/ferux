//! Test kernel: the kernel cannot write to the memory of a program.
//!
//! Needs a CPU with SMAP. First runs a program that sets the alignment check
//! flag, which would turn SMAP off in the kernel if it stayed set. Then the
//! kernel writes to the memory of the program, in its address space. The panic
//! handler checks that the CPU reported a page fault with error code 0x3 (a
//! write to a page that is mapped) and the address in CR2, then reports the
//! result to QEMU.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::panic::PanicInfo;
use core::sync::atomic::{AtomicU64, Ordering};

use ferux_core::cpu::trigger::ALIGNMENT_CHECK_FLAG;
use ferux_core::cpu::user_mode::{self, UserContext};
use ferux_core::cpu::{self, gdt, idt};
use ferux_core::paging::PAGE_SIZE;
use ferux_core::paging::user_space::{Access, UserSpace};
use ferux_core::qemu::{self, Outcome};
use ferux_core::{frames, paging};
use kernel::{info, log};

ferux_core::entry_point!(main);

/// Where the program has its code.
const CODE: u64 = 0x40_0000;

/// The page for the stack of the program.
const STACK_PAGE: u64 = 0x7fff_ffff_e000;

/// The memory that the kernel tries to write to.
const TARGET: u64 = 0x50_0000;

/// The address that the page fault report must have. 0 until the kernel uses it.
static ADDRESS: AtomicU64 = AtomicU64::new(0);

fn main() -> ! {
    log::init();
    gdt::init().expect("the GDT is loaded only once, here");
    idt::init(log::report_breakpoint).expect("the IDT is loaded only once, here");
    frames::init().expect("the memory map has usable memory");
    paging::init().expect("the page tables are switched only once, here");
    cpu::enable_interrupts().expect("the IDT is loaded and no lock is held");

    let mut space = UserSpace::new().expect("there is enough memory");
    for (address, access) in [
        (CODE, Access::Executable),
        (STACK_PAGE, Access::Writable),
        (TARGET, Access::Writable),
    ] {
        space
            .map(address, 1, access)
            .expect("the page is free, and there is enough memory");
    }
    let code = [
        0x68, 0x02, 0x00, 0x04, 0x00, // push 0x40002, with the alignment check flag
        0x9d, // popfq
        0xcc, // int3
    ];
    space
        .fill(CODE, &code)
        .expect("the program has a code page");
    let mut context = UserContext::new(CODE, STACK_PAGE + PAGE_SIZE);
    let exit = user_mode::run(&mut context, &mut space);
    info!("{exit:?}, flags {:#x}", context.rflags);
    assert!(
        context.rflags & ALIGNMENT_CHECK_FLAG != 0,
        "the program did not set the flag"
    );

    ADDRESS.store(TARGET, Ordering::Relaxed);
    space.activate(|active| active.write(TARGET))
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, |token, info| {
        log::report_panic(token, info);
        let address = ADDRESS.load(Ordering::Relaxed);
        qemu::exit(if address != 0 && qemu::is_page_fault(info, 0x3, address) {
            Outcome::Success
        } else {
            Outcome::Failure
        })
    })
}
