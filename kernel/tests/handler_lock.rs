//! Test kernel: a handler that returns without releasing a lock causes a panic.
//!
//! The breakpoint function first releases its lock, while the interrupted code
//! holds another one. That is allowed. The second time, it keeps its lock.
//! `cargo xtask test` checks that the serial output has the panic report.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::mem;
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicBool, Ordering};

use ferux_core::cpu::idt::Frame;
use ferux_core::cpu::{gdt, idt, trigger};
use ferux_core::qemu::{self, Outcome};
use ferux_core::sync::SpinLock;
use kernel::{error, info, log};

ferux_core::entry_point!(main);

/// The lock that the interrupted code holds.
static OUTSIDE: SpinLock<u32> = SpinLock::new(0);

/// The lock that the breakpoint function takes.
static INSIDE: SpinLock<u32> = SpinLock::new(0);

/// Whether the breakpoint function keeps its lock.
static KEEP: AtomicBool = AtomicBool::new(false);

fn on_breakpoint(_frame: &Frame) {
    let guard = INSIDE.lock();
    if KEEP.load(Ordering::Relaxed) {
        mem::forget(guard);
    }
}

fn main() -> ! {
    log::init();
    gdt::init().expect("the GDT is loaded only once, here");
    idt::init(on_breakpoint).expect("the IDT is loaded only once, here");

    let outside = OUTSIDE.lock();
    trigger::breakpoint();
    drop(outside);
    info!("the interrupted code may hold a lock");

    KEEP.store(true, Ordering::Relaxed);
    trigger::breakpoint();
    error!("failed: the handler returned without releasing its lock");
    qemu::exit(Outcome::Failure)
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, log::report_panic)
}
