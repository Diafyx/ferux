//! Test kernel: a thread that ends with a lock held causes a panic.
//!
//! The closure passes the guard of a lock to `mem::forget`, so nothing would ever
//! release that lock. `cargo xtask test` checks that the serial output has the
//! panic report, with the thread that made the mistake and not the next one.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::mem;
use core::panic::PanicInfo;

use ferux_core::cpu::{self, gdt, idt};
use ferux_core::sync::SpinLock;
use ferux_core::{frames, paging, thread};
use kernel::{info, log};

ferux_core::entry_point!(main);

static LOCK: SpinLock<()> = SpinLock::new(());

fn main() -> ! {
    log::init();
    gdt::init().expect("the GDT is loaded only once, here");
    idt::init(log::report_breakpoint).expect("the IDT is loaded only once, here");
    frames::init().expect("the memory map has usable memory");
    paging::init().expect("the page tables are switched only once, here");
    cpu::enable_interrupts().expect("the IDT is loaded and no lock is held");
    thread::init().expect("threads are started only once, here");
    thread::spawn("tidy", || drop(LOCK.lock())).expect("there is enough memory");
    thread::yield_now();
    info!("a thread may end after it released a lock");
    thread::spawn("forgetful", || mem::forget(LOCK.lock())).expect("there is enough memory");
    loop {
        thread::yield_now();
    }
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, log::report_panic)
}
