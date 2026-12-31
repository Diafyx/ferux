//! Test kernel: dropping an address space that the CPU uses must panic.
//!
//! The CPU would go on with page tables that belong to other code. `cargo xtask test`
//! checks that the serial output has the panic report. The kernel prints it while the
//! CPU still uses the page tables of the program.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::panic::PanicInfo;

use ferux_core::cpu::{gdt, idt};
use ferux_core::paging::user_space::UserSpace;
use ferux_core::{frames, paging};
use kernel::{info, log};

ferux_core::entry_point!(main);

fn main() -> ! {
    log::init();
    gdt::init().expect("the GDT is loaded only once, here");
    idt::init(log::report_breakpoint).expect("the IDT is loaded only once, here");
    frames::init().expect("the memory map has usable memory");
    paging::init().expect("the page tables are switched only once, here");
    let space = UserSpace::new().expect("there is enough memory");
    space.activate(|_| ());
    drop(space);
    info!("an address space may be dropped after the CPU used it");
    let space = UserSpace::new().expect("there is enough memory");
    space.drop_while_active()
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, log::report_panic)
}
