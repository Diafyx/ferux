//! Test kernel: a deep chain of calls overflows the stack of a thread.
//!
//! Runs a function that calls itself without end in a thread. Each call has a small
//! stack frame, so the stack reaches its guard page one call at a time.
//! `cargo xtask test` checks that the report is a double fault, says that the stack
//! of a thread overflowed, and has the name of that thread. Another thread has the
//! stack below, so there is mapped memory on the other side of the guard pages.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::hint::black_box;
use core::panic::PanicInfo;

use ferux_core::cpu::{self, gdt, idt};
use ferux_core::{frames, paging, thread};
use kernel::{info, log};

ferux_core::entry_point!(main);

fn main() -> ! {
    log::init();
    gdt::init().expect("the GDT is loaded only once, here");
    idt::init(log::report_breakpoint).expect("the IDT is loaded only once, here");
    frames::init().expect("the memory map has usable memory");
    paging::init().expect("the page tables are switched only once, here");
    cpu::enable_interrupts().expect("the IDT is loaded and no lock is held");
    thread::init().expect("threads are started only once, here");
    thread::spawn("waiting", || {
        loop {
            thread::yield_now();
        }
    })
    .expect("there is enough memory");
    thread::spawn("deep", overflow).expect("there is enough memory");
    loop {
        thread::yield_now();
    }
}

fn overflow() {
    info!("the thread runs");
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
