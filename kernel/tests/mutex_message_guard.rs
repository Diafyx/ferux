//! Test kernel: a panic message that owns the guard of a mutex is reported.
//!
//! Another thread waits for the mutex. The message drops the guard in the middle of the
//! report, which must neither stop the report nor let the other thread run. After the
//! report, the panic handler locks the mutex, which must halt the CPU core. `cargo xtask
//! test` checks the serial output.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::cell::Cell;
use core::fmt;
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use ferux_core::cpu::{self, gdt, idt};
use ferux_core::serial::COM1;
use ferux_core::sync::{Mutex, MutexGuard};
use ferux_core::{frames, paging, thread};
use kernel::{error, log};

ferux_core::entry_point!(main);

static VALUE: Mutex<u32> = Mutex::new(1);

/// Set right before the other thread asks for the mutex.
static ASKING: AtomicBool = AtomicBool::new(false);

/// How often the message was formatted.
static FORMATTED: AtomicU32 = AtomicU32::new(0);

/// Shows the value of the guard, then drops the guard.
struct Message(Cell<Option<MutexGuard<'static, u32>>>);

impl fmt::Display for Message {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The report formats the message once for each output.
        FORMATTED.fetch_add(1, Ordering::Relaxed);
        let Some(guard) = self.0.take() else {
            return f.write_str("the guard is gone");
        };
        write!(f, "value {}", *guard)?;
        drop(guard);
        f.write_str(", the guard is dropped")
    }
}

fn main() -> ! {
    log::init();
    gdt::init().expect("the GDT is loaded only once, here");
    idt::init(log::report_breakpoint).expect("the IDT is loaded only once, here");
    frames::init().expect("the memory map has usable memory");
    paging::init().expect("the page tables are switched only once, here");
    cpu::enable_interrupts().expect("the IDT is loaded and no lock is held");
    thread::init().expect("threads are started only once, here");
    let guard = VALUE.lock();
    thread::spawn("waiting", || {
        ASKING.store(true, Ordering::Relaxed);
        *VALUE.lock() += 1;
        error!("failed: the thread got the mutex");
    })
    .expect("there is enough memory");
    // The timer is off, so the other thread runs until it waits.
    while !ASKING.load(Ordering::Relaxed) {
        thread::yield_now();
    }
    let message = Message(Cell::new(Some(guard)));
    panic!("{message}");
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, |token, info| {
        log::report_panic(token, info);
        let count = FORMATTED.load(Ordering::Relaxed);
        COM1.write_fmt_in_panic(token, format_args!("the message was shown {count} times\n"));
        let _guard = VALUE.lock();
        COM1.write_fmt_in_panic(token, format_args!("failed: `lock` returned\n"));
    })
}
