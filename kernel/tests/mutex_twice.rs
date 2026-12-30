//! Test kernel: a thread that locks a mutex twice must panic.
//!
//! It would wait for itself forever. `cargo xtask test` checks that the serial output
//! has the panic report, with the thread and the line that made the mistake.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::panic::PanicInfo;

use ferux_core::cpu::{self, gdt, idt};
use ferux_core::sync::Mutex;
use ferux_core::{frames, paging, thread};
use kernel::{info, log};

ferux_core::entry_point!(main);

static MUTEX: Mutex<u32> = Mutex::new(0);

fn main() -> ! {
    log::init();
    gdt::init().expect("the GDT is loaded only once, here");
    idt::init(log::report_breakpoint).expect("the IDT is loaded only once, here");
    frames::init().expect("the memory map has usable memory");
    paging::init().expect("the page tables are switched only once, here");
    cpu::enable_interrupts().expect("the IDT is loaded and no lock is held");
    thread::init().expect("threads are started only once, here");
    thread::spawn("hasty", || {
        *MUTEX.lock() += 1;
        *MUTEX.lock() += 1;
        info!("a thread may lock a mutex again after it unlocked it");
        let _first = MUTEX.lock();
        let _second = MUTEX.lock();
    })
    .expect("there is enough memory");
    thread::wait_forever()
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, log::report_panic)
}
