//! Test kernel: an interrupt handler that allocates causes a panic.
//!
//! The tick function allocates. `cargo xtask test` checks that the serial
//! output has the panic report.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::boxed::Box;
use core::hint::black_box;
use core::mem;
use core::panic::PanicInfo;

use ferux_core::cpu::{self, gdt, idt};
use ferux_core::{frames, paging, timer};
use kernel::{info, log};

ferux_core::entry_point!(main);

fn on_tick() {
    // The memory is not freed, because freeing in a handler panics with the
    // same message.
    mem::forget(black_box(Box::new(1u64)));
}

fn main() -> ! {
    log::init();
    gdt::init().expect("the GDT is loaded only once, here");
    idt::init(log::report_breakpoint).expect("the IDT is loaded only once, here");
    frames::init().expect("the memory map has usable memory");
    paging::init().expect("the page tables are switched only once, here");
    on_tick();
    info!("the heap works outside of a handler");
    timer::init(Some(on_tick)).expect("the timer is started only once, here");
    cpu::enable_interrupts().expect("the IDT is loaded and no lock is held");
    cpu::idle_forever()
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, log::report_panic)
}
