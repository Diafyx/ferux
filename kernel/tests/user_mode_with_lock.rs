//! Test kernel: running a program with a lock held causes a panic.
//!
//! Other code could wait for the lock for as long as the program runs. `cargo xtask test`
//! checks that the serial output has the panic report.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::panic::PanicInfo;

use ferux_core::cpu::user_mode::{self, UserContext};
use ferux_core::cpu::{self, gdt, idt};
use ferux_core::paging::user_space::{Access, UserSpace};
use ferux_core::sync::SpinLock;
use ferux_core::{frames, paging};
use kernel::{info, log};

ferux_core::entry_point!(main);

/// Where the program has its code.
const CODE: u64 = 0x40_0000;

static LOCK: SpinLock<()> = SpinLock::new(());

fn main() -> ! {
    log::init();
    gdt::init().expect("the GDT is loaded only once, here");
    idt::init(log::report_breakpoint).expect("the IDT is loaded only once, here");
    frames::init().expect("the memory map has usable memory");
    paging::init().expect("the page tables are switched only once, here");
    cpu::enable_interrupts().expect("the IDT is loaded and no lock is held");
    let mut space = UserSpace::new().expect("there is enough memory");
    space
        .map(CODE, 1, Access::Executable)
        .expect("the page is free, and there is enough memory");
    drop(LOCK.lock());
    user_mode::run(&mut UserContext::new(CODE, 0), &mut space);
    info!("a program may run after the lock was released");
    let _guard = LOCK.lock();
    user_mode::run(&mut UserContext::new(CODE, 0), &mut space);
    panic!("a program ran while a lock was held");
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, log::report_panic)
}
