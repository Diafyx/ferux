//! Test kernel: a machine check prints its report.
//!
//! Switches to Ferux's own page tables, writes `READY`, then sleeps with a stack
//! pointer that points to no memory.
//!
//! The runner raises a machine check through the QEMU monitor (see the
//! `machine_check` case in `xtask/src/test.rs`), and checks the report. It can
//! only appear if machine checks are turned on in the CPU and the handler runs
//! on its own stack.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::panic::PanicInfo;

use ferux_core::cpu::{gdt, idt, trigger};
use ferux_core::serial::COM1;
use ferux_core::{frames, paging};
use kernel::log;

ferux_core::entry_point!(main);

fn main() -> ! {
    log::init();
    gdt::init().expect("the GDT is loaded only once, here");
    idt::init(log::report_breakpoint).expect("the IDT is loaded only once, here");
    frames::init().expect("the memory map has usable memory");
    paging::init().expect("the page tables are switched only once, here");
    // Not through the log: it also draws each line on the screen, and the
    // machine check could arrive before the registers have their patterns.
    COM1.write_str("READY\n");
    trigger::sleep_without_a_stack()
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, log::report_panic)
}
