//! Test kernel: a page fault prints its report.
//!
//! Reads an address that is not mapped. `cargo xtask test` checks that the
//! report has the exception, the error code, CR2 with the faulting address,
//! and every register with its pattern.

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
    trigger::page_fault()
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, log::report_panic)
}
