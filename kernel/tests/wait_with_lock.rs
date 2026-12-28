//! Test kernel: a thread that holds a lock must not wait for an event.
//!
//! The thread that causes the event could need the same lock. The wait is refused
//! even if the event has happened already. `cargo xtask test` checks that the serial
//! output has the panic report, with the thread that made the mistake.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::panic::PanicInfo;

use ferux_core::cpu::{self, gdt, idt};
use ferux_core::sync::SpinLock;
use ferux_core::thread::{self, WaitQueue};
use ferux_core::{frames, paging};
use kernel::{info, log};

ferux_core::entry_point!(main);

static LOCK: SpinLock<()> = SpinLock::new(());
static EVENT: WaitQueue = WaitQueue::new();

fn main() -> ! {
    log::init();
    gdt::init().expect("the GDT is loaded only once, here");
    idt::init(log::report_breakpoint).expect("the IDT is loaded only once, here");
    frames::init().expect("the memory map has usable memory");
    paging::init().expect("the page tables are switched only once, here");
    cpu::enable_interrupts().expect("the IDT is loaded and no lock is held");
    thread::init().expect("threads are started only once, here");
    thread::spawn("careless", || {
        drop(LOCK.lock());
        EVENT.wait_until(|| Some(()));
        info!("a thread may wait after it released a lock");
        let guard = LOCK.lock();
        EVENT.wait_until(|| Some(()));
        drop(guard);
    })
    .expect("there is enough memory");
    thread::wait_forever()
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, log::report_panic)
}
