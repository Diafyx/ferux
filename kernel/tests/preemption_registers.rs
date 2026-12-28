//! Test kernel: a thread that the timer pauses keeps all of its registers.
//!
//! Three threads load known values into all general-purpose registers except RSP and
//! wait in a loop that changes none of them and never yields. Each register of each
//! thread has a value of its own. After 20 turns of the main thread, the threads
//! compare their registers. Each one was paused at least once for every such turn.
//! Logs each check, then reports the result to QEMU.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::hint;
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicU64, Ordering};

use ferux_core::cpu::{self, gdt, idt};
use ferux_core::qemu::{self, Outcome};
use ferux_core::thread::{self, switch_test};
use ferux_core::{frames, paging, timer};
use kernel::{error, info, log};

ferux_core::entry_point!(main);

/// How many threads hold values in their registers.
const THREADS: u64 = 3;

/// How many turns the main thread waits for.
const TURNS: u64 = 20;

/// How many threads have ended.
static ENDED: AtomicU64 = AtomicU64::new(0);

fn main() -> ! {
    log::init();
    gdt::init().expect("the GDT is loaded only once, here");
    idt::init(log::report_breakpoint).expect("the IDT is loaded only once, here");
    frames::init().expect("the memory map has usable memory");
    paging::init().expect("the page tables are switched only once, here");
    timer::init(None).expect("the timer is started only once, here");
    cpu::enable_interrupts().expect("the IDT is loaded and no lock is held");
    thread::init().expect("threads are started only once, here");

    for _ in 0..THREADS {
        thread::spawn("registers", || {
            let number = thread::current().expect("threads are started").number();
            // Different in both halves of a register.
            let kept = switch_test::hold_registers(number * 0x1111_0000_1111_0000);
            check("every register keeps its value", kept);
            ENDED.fetch_add(1, Ordering::Relaxed);
        })
        .expect("there is enough memory");
    }
    switch_test::watch_registers(THREADS, TURNS);
    while ENDED.load(Ordering::Relaxed) < THREADS {
        hint::spin_loop();
    }
    check("interrupts are still on", cpu::may_wait());
    qemu::exit(Outcome::Success)
}

/// Logs the result of a check. If it failed, ends the test. Interrupts are off, so
/// that the log does not let another thread run.
fn check(name: &str, ok: bool) {
    cpu::without_interrupts(|| {
        if !ok {
            error!("failed: {name}");
            qemu::exit(Outcome::Failure);
        }
        info!("ok: {name}");
    });
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, |token, info| {
        log::report_panic(token, info);
        qemu::exit(Outcome::Failure)
    })
}
