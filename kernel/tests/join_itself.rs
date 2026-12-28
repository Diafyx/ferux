//! Test kernel: a thread that waits for its own end must panic.
//!
//! It would wait forever. `cargo xtask test` checks that the serial output has the
//! panic report, with the thread that made the mistake.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::panic::PanicInfo;

use ferux_core::cpu::{self, gdt, idt};
use ferux_core::sync::SpinLock;
use ferux_core::thread::{self, JoinHandle, WaitQueue};
use ferux_core::{frames, paging};
use kernel::{info, log};

ferux_core::entry_point!(main);

static HANDLE: SpinLock<Option<JoinHandle<()>>> = SpinLock::new(None);
static ARRIVED: WaitQueue = WaitQueue::new();

fn main() -> ! {
    log::init();
    gdt::init().expect("the GDT is loaded only once, here");
    idt::init(log::report_breakpoint).expect("the IDT is loaded only once, here");
    frames::init().expect("the memory map has usable memory");
    paging::init().expect("the page tables are switched only once, here");
    cpu::enable_interrupts().expect("the IDT is loaded and no lock is held");
    thread::init().expect("threads are started only once, here");
    let handle = thread::spawn("circle", || {
        let handle = ARRIVED.wait_until(|| HANDLE.lock().take());
        info!("a thread has its own handle");
        handle.join();
    });
    *HANDLE.lock() = Some(handle.expect("there is enough memory"));
    ARRIVED.wake_one();
    thread::wait_forever()
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, log::report_panic)
}
