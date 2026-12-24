//! Test kernel: a non-maskable interrupt prints its report.
//!
//! Runs the handler with `int 2`, with a stack pointer that points to no
//! memory. `cargo xtask test` checks the report, which can only appear if the
//! handler runs on its own stack.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::panic::PanicInfo;

use ferux_core::cpu::{gdt, idt, trigger};
use kernel::log;

ferux_core::entry_point!(main);

fn main() -> ! {
    log::init();
    gdt::init().expect("the GDT is loaded only once, here");
    idt::init(log::report_breakpoint).expect("the IDT is loaded only once, here");
    trigger::non_maskable_interrupt()
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, log::report_panic)
}
