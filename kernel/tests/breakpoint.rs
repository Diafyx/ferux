//! Test kernel: a breakpoint is logged and the code continues.
//!
//! Checks that `idt::init` is refused before the GDT is loaded and when it
//! runs a second time, that `int3` runs the breakpoint function with every
//! register saved in its place, and that every register is restored when
//! the code continues. Logs each check, then reports the result to QEMU.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::panic::PanicInfo;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use ferux_core::cpu::idt::{self, Frame, InitError};
use ferux_core::cpu::{gdt, trigger};
use ferux_core::qemu::{self, Outcome};
use kernel::{error, info, log};

ferux_core::entry_point!(main);

/// How often [`on_breakpoint`] ran.
static CALLS: AtomicU32 = AtomicU32::new(0);

/// Whether [`on_breakpoint`] saw every register with its pattern.
static SAW_PATTERNS: AtomicBool = AtomicBool::new(false);

fn on_breakpoint(frame: &Frame) {
    CALLS.fetch_add(1, Ordering::Relaxed);
    SAW_PATTERNS.store(frame.registers == trigger::PATTERNS, Ordering::Relaxed);
    log::report_breakpoint(frame);
    info!("registers at the breakpoint:\n{}", frame.registers);
}

fn main() -> ! {
    log::init();
    let before_gdt = idt::init(on_breakpoint);
    gdt::init().expect("the GDT is loaded only once, here");
    let first = idt::init(on_breakpoint);
    let second = idt::init(on_breakpoint);

    // Without an IDT, `int3` would reset the machine, so only run it after
    // a successful init.
    let restored = first.is_ok() && trigger::breakpoint();

    let checks = [
        (
            "init before the GDT is refused",
            before_gdt == Err(InitError::GdtNotLoaded),
        ),
        ("the first init succeeds", first.is_ok()),
        (
            "a second init is refused",
            second == Err(InitError::AlreadyLoaded),
        ),
        (
            "the breakpoint function ran once",
            CALLS.load(Ordering::Relaxed) == 1,
        ),
        (
            "the breakpoint function saw every register",
            SAW_PATTERNS.load(Ordering::Relaxed),
        ),
        ("every register was restored after the breakpoint", restored),
    ];

    let mut passed = true;
    for (check, ok) in checks {
        if ok {
            info!("ok: {check}");
        } else {
            error!("failed: {check}");
            passed = false;
        }
    }
    qemu::exit(if passed {
        Outcome::Success
    } else {
        Outcome::Failure
    })
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, |token, info| {
        log::report_panic(token, info);
        qemu::exit(Outcome::Failure)
    })
}
