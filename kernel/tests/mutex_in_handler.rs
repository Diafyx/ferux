//! Test kernel: a handler must not lock a mutex, also not without waiting.
//!
//! The owner would be the interrupted thread, which knows nothing about it. `cargo xtask
//! test` checks that the serial output has the panic report.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::panic::PanicInfo;

use ferux_core::cpu::idt::Frame;
use ferux_core::cpu::{self, gdt, idt, trigger};
use ferux_core::sync::Mutex;
use ferux_core::{frames, paging, thread};
use kernel::{error, info, log};

ferux_core::entry_point!(main);

static MUTEX: Mutex<()> = Mutex::new(());

fn on_breakpoint(_frame: &Frame) {
    let taken = MUTEX.try_lock().is_some();
    error!("failed: a handler tried to lock a mutex, with the result {taken}");
}

fn main() -> ! {
    log::init();
    gdt::init().expect("the GDT is loaded only once, here");
    idt::init(on_breakpoint).expect("the IDT is loaded only once, here");
    frames::init().expect("the memory map has usable memory");
    paging::init().expect("the page tables are switched only once, here");
    cpu::enable_interrupts().expect("the IDT is loaded and no lock is held");
    thread::init().expect("threads are started only once, here");
    if MUTEX.try_lock().is_some() {
        info!("a thread may try to lock a mutex");
    }
    trigger::breakpoint();
    thread::wait_forever()
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, log::report_panic)
}
