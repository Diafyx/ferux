//! Test kernel: code that does not handle a failed allocation gets a panic
//! report.
//!
//! Allocates blocks and never frees them, until no memory is left.
//! `cargo xtask test` checks that the serial output has the report.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::vec::Vec;
use core::hint::black_box;
use core::panic::PanicInfo;

use ferux_core::cpu::{gdt, idt};
use ferux_core::{frames, paging};
use kernel::{info, log};

ferux_core::entry_point!(main);

fn main() -> ! {
    log::init();
    gdt::init().expect("the GDT is loaded only once, here");
    idt::init(log::report_breakpoint).expect("the IDT is loaded only once, here");
    frames::init().expect("the memory map has usable memory");
    paging::init().expect("the page tables are switched only once, here");
    info!("using up all memory");
    loop {
        core::mem::forget(black_box(Vec::<u8>::with_capacity(1024)));
    }
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, log::report_panic)
}
