//! Test kernel: a stack frame larger than the kernel stack hits the guard
//! page.
//!
//! Unmaps the guard page below the kernel stack, then calls a function whose
//! stack frame is twice as large as the whole kernel stack. Without stack
//! probes, the frame would reach past the guard page into the memory below.
//! The probes touch each page of the frame from the top down, so the first
//! page they touch below the stack is the guard page. `cargo xtask test`
//! checks that the report is a double fault that names the kernel stack
//! overflow.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::hint::black_box;
use core::panic::PanicInfo;

use ferux_core::cpu::{gdt, idt};
use ferux_core::stack::{self, KERNEL_STACK_SIZE};
use kernel::{info, log};

ferux_core::entry_point!(main);

fn main() -> ! {
    log::init();
    gdt::init().expect("the GDT is loaded only once, here");
    idt::init(log::report_breakpoint).expect("the IDT is loaded only once, here");
    stack::protect().expect("the kernel stack guard page is unmapped only once, here");
    info!("guard page: {:#x?}", stack::guard_page());
    large_frame();
    panic!("the large frame fit on the stack");
}

/// Has a stack frame twice as large as the kernel stack. `black_box` keeps
/// the compiler from removing the array.
#[inline(never)]
fn large_frame() {
    let mut frame = [0u8; 2 * KERNEL_STACK_SIZE];
    black_box(&mut frame);
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, log::report_panic)
}
