//! Test kernel: a deep chain of calls overflows the stack of a thread.
//!
//! Runs a function that calls itself without end on a new stack. Each call has a
//! small stack frame, so the stack reaches its guard page one call at a time.
//! `cargo xtask test` checks that the report is a double fault with an address in
//! that guard page. The stack is the first kernel memory that this kernel uses, so
//! its guard page is the first page of the range for kernel memory.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::hint::black_box;
use core::panic::PanicInfo;

use ferux_core::cpu::{gdt, idt};
use ferux_core::thread::switch_test;
use ferux_core::{frames, paging};
use kernel::{info, log};

ferux_core::entry_point!(main);

fn main() -> ! {
    log::init();
    gdt::init().expect("the GDT is loaded only once, here");
    idt::init(log::report_breakpoint).expect("the IDT is loaded only once, here");
    frames::init().expect("the memory map has usable memory");
    paging::init().expect("the page tables are switched only once, here");
    let result = switch_test::start(overflow);
    panic!("the recursion returned: {result:?}");
}

fn overflow() {
    info!("running on the second stack");
    recurse(0);
}

/// Calls itself until the stack overflows. `black_box` keeps the compiler
/// from turning the recursion into a loop, and the depth check keeps it from
/// treating the recursion as endless.
fn recurse(depth: u64) -> u64 {
    if depth == u64::MAX {
        return depth;
    }
    black_box(recurse(black_box(depth + 1)))
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, log::report_panic)
}
