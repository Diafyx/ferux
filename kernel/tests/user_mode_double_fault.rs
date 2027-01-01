//! Test kernel: a double fault stops the kernel, also if a program was running.
//!
//! The TSS has no usable stack pointer, so the CPU cannot save the state when the program
//! causes an exception. The handler of the double fault has a stack of its own. `cargo
//! xtask test` checks that the report has the state of the program. The kernel prints it
//! while the CPU still uses the page tables of the program.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::panic::PanicInfo;

use ferux_core::cpu::trigger::PATTERNS;
use ferux_core::cpu::user_mode::{self, UserContext};
use ferux_core::cpu::{self, gdt, idt};
use ferux_core::paging::user_space::{Access, UserSpace};
use ferux_core::{frames, paging};
use kernel::log;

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
    // `int3`.
    space
        .fill(CODE, &[0xcc])
        .expect("the program has a code page");
    let mut context = UserContext::new(CODE, 0x7000);
    context.registers = PATTERNS;
    user_mode::run_without_entry_stack(&mut context, &mut space)
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, log::report_panic)
}
