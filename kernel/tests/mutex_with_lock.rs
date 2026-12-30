//! Test kernel: a thread that holds a spin lock must not lock a mutex.
//!
//! It could have to wait, and nobody else could take the spin lock meanwhile. This is
//! refused even if the mutex is free. `cargo xtask test` checks that the serial output
//! has the panic report, with the thread and the line that made the mistake.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::panic::PanicInfo;

use ferux_core::cpu::{self, gdt, idt};
use ferux_core::sync::{Mutex, SpinLock};
use ferux_core::{frames, paging, thread};
use kernel::{info, log};

ferux_core::entry_point!(main);

static LOCK: SpinLock<()> = SpinLock::new(());
static MUTEX: Mutex<()> = Mutex::new(());

fn main() -> ! {
    log::init();
    gdt::init().expect("the GDT is loaded only once, here");
    idt::init(log::report_breakpoint).expect("the IDT is loaded only once, here");
    frames::init().expect("the memory map has usable memory");
    paging::init().expect("the page tables are switched only once, here");
    cpu::enable_interrupts().expect("the IDT is loaded and no lock is held");
    thread::init().expect("threads are started only once, here");
    thread::spawn("careless", || {
        let mutex = MUTEX.lock();
        let lock = LOCK.lock();
        drop(lock);
        drop(mutex);
        info!("a thread may take a spin lock while it holds a mutex");
        let _lock = LOCK.lock();
        let _mutex = MUTEX.lock();
    })
    .expect("there is enough memory");
    thread::wait_forever()
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, log::report_panic)
}
