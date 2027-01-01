//! Test kernel: an exception in the kernel still stops it after a program has run.
//!
//! A program causes a page fault, which ends only its run. Then the kernel causes one.
//! `cargo xtask test` checks that the report has the state of the kernel.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::panic::PanicInfo;

use ferux_core::cpu::user_mode::{self, Exit, UserContext};
use ferux_core::cpu::{self, gdt, idt, trigger};
use ferux_core::paging::user_space::{Access, UserSpace};
use ferux_core::{frames, paging};
use kernel::{info, log};

ferux_core::entry_point!(main);

/// Where the program has its code.
const CODE: u64 = 0x40_0000;

fn main() -> ! {
    log::init();
    gdt::init().expect("the GDT is loaded only once, here");
    idt::init(log::report_breakpoint).expect("the IDT is loaded only once, here");
    frames::init().expect("the memory map has usable memory");
    paging::init().expect("the page tables are switched only once, here");
    cpu::enable_interrupts().expect("the IDT is loaded and no lock is held");
    let mut space = UserSpace::new().expect("there is enough memory");
    space
        .map(CODE, 1, Access::Executable)
        .expect("the page is free, and there is enough memory");
    // The page holds zeros: `add byte ptr [rax], al`. RAX is 0, and nothing is mapped
    // there.
    let mut context = UserContext::new(CODE, 0);
    match user_mode::run(&mut context, &mut space) {
        Exit::Exception(exception) => info!("The program ended: {exception}"),
        Exit::SystemCall => panic!("the program has no system call"),
        Exit::InvalidContext(error) => panic!("the program did not run: {error:?}"),
    }
    drop(space);
    trigger::page_fault()
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, log::report_panic)
}
