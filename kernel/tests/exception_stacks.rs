//! Test kernel: an overflow of an exception stack is reported.
//!
//! A machine check, a non-maskable interrupt and a double fault each run their
//! handler on a stack of their own. The handler panics, so the panic handler
//! runs on that stack too. Here, it calls a function that calls itself without
//! end. The overflow must hit the guard page below the stack, which gives a
//! double fault that names the stack. The steps, by the number of the panic:
//!
//! 0. The runner raises a machine check through the QEMU monitor. Its stack
//!    overflows.
//! 1. The double fault handler raises a non-maskable interrupt.
//! 2. The stack for non-maskable interrupts overflows.
//! 3. The double fault stack overflows. The CPU can still report that, because
//!    it starts the next double fault handler at the top of the same stack.
//! 4. The panic report is printed. Then the double fault stack overflows again,
//!    while the report still runs.
//! 5. A second panic during a report halts the CPU core without a message.
//!    `cargo xtask test` checks that the CPU did not reset.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::hint::black_box;
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicU32, Ordering};

use ferux_core::cpu::{self, gdt, idt, trigger};
use ferux_core::serial::COM1;
use ferux_core::{frames, paging, stack};
use kernel::{info, log};

ferux_core::entry_point!(main);

/// How many times the panic handler has started.
static PANICS: AtomicU32 = AtomicU32::new(0);

fn main() -> ! {
    log::init();
    gdt::init().expect("the GDT is loaded only once, here");
    idt::init(log::report_breakpoint).expect("the IDT is loaded only once, here");
    stack::protect().expect("the stack guard pages are unmapped only once, here");
    check_guard_pages();
    frames::init().expect("the memory map has usable memory");
    paging::init().expect("the page tables are switched only once, here");
    check_guard_pages();
    COM1.write_str("READY\n");
    cpu::halt_forever()
}

/// Checks that the guard page below each stack is not mapped.
fn check_guard_pages() {
    for (name, guard) in stack::guard_pages() {
        let address = guard.address();
        info!("guard page of the {name} stack: {address:#x}");
        assert_eq!(paging::lookup(address), Ok(None), "the {name} stack");
    }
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
    let number = PANICS.fetch_add(1, Ordering::Relaxed);
    if number >= 4 {
        ferux_core::panic::report_and_halt(info, |token, info| {
            log::report_panic(token, info);
            COM1.write_fmt_in_panic(token, format_args!("the report is finished\n"));
            recurse(0);
        });
    }
    info!("panic {number}: {}", info.message());
    if number == 1 {
        trigger::non_maskable_interrupt();
    }
    recurse(0);
    cpu::halt_forever()
}
