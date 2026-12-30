//! Test kernel: a thread that holds a lock must not sleep.
//!
//! Other threads could need the lock meanwhile. `cargo xtask test` checks that the
//! serial output has the panic report, with the thread that made the mistake.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::panic::PanicInfo;
use core::time::Duration;

use ferux_core::cpu::{self, gdt, idt};
use ferux_core::sync::SpinLock;
use ferux_core::{frames, paging, thread, timer};
use kernel::{info, log};

ferux_core::entry_point!(main);

static LOCK: SpinLock<()> = SpinLock::new(());

fn main() -> ! {
    log::init();
    gdt::init().expect("the GDT is loaded only once, here");
    idt::init(log::report_breakpoint).expect("the IDT is loaded only once, here");
    frames::init().expect("the memory map has usable memory");
    paging::init().expect("the page tables are switched only once, here");
    timer::init(None).expect("the timer is started only once, here");
    cpu::enable_interrupts().expect("the IDT is loaded and no lock is held");
    thread::init().expect("threads are started only once, here");
    thread::spawn("careless", || {
        drop(LOCK.lock());
        thread::sleep(Duration::from_millis(1));
        info!("a thread may sleep after it released a lock");
        let guard = LOCK.lock();
        thread::sleep(Duration::from_millis(1));
        drop(guard);
    })
    .expect("there is enough memory");
    thread::wait_forever()
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, log::report_panic)
}
