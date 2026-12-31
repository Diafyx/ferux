//! Test kernel: a breakpoint is logged and the code continues.
//!
//! Checks that `idt::init` is refused before the GDT is loaded and when it
//! runs a second time, that `int3` runs the breakpoint function with every
//! register saved in its place, and that every register is restored when
//! the code continues. A second breakpoint checks the direction flag and the
//! alignment check flag: the breakpoint function runs with both clear, also if
//! the interrupted code has set them, and that code gets them back. Logs each
//! check, then reports the result to QEMU.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::panic::PanicInfo;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use ferux_core::cpu::idt::{self, Frame, InitError};
use ferux_core::cpu::{gdt, trigger};
use ferux_core::qemu::{self, Outcome};
use kernel::{error, info, log};

ferux_core::entry_point!(main);

/// How often [`on_breakpoint`] ran.
static CALLS: AtomicU32 = AtomicU32::new(0);

/// Whether [`on_breakpoint`] saw every register with its pattern.
static SAW_PATTERNS: AtomicBool = AtomicBool::new(false);

/// The two flags that the second breakpoint sets.
const FLAGS: u64 = trigger::DIRECTION_FLAG | trigger::ALIGNMENT_CHECK_FLAG;

/// The flags that [`on_breakpoint`] ran with the last time.
static HANDLER_FLAGS: AtomicU64 = AtomicU64::new(0);

/// The flags in the frame that [`on_breakpoint`] got the last time.
static SAVED_FLAGS: AtomicU64 = AtomicU64::new(0);

fn on_breakpoint(frame: &Frame) {
    HANDLER_FLAGS.store(trigger::flags(), Ordering::Relaxed);
    SAVED_FLAGS.store(frame.rflags, Ordering::Relaxed);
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
    let calls = CALLS.load(Ordering::Relaxed);
    let saw_patterns = SAW_PATTERNS.load(Ordering::Relaxed);
    let flags_before = trigger::flags() & FLAGS;
    let flags_after = if first.is_ok() {
        trigger::breakpoint_with_flags()
    } else {
        0
    };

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
        ("the breakpoint function ran once", calls == 1),
        ("the breakpoint function saw every register", saw_patterns),
        ("every register was restored after the breakpoint", restored),
        (
            "the breakpoint function ran again with the flags set",
            flags_before == 0 && CALLS.load(Ordering::Relaxed) == 2,
        ),
        (
            "the frame has both flags of the interrupted code",
            SAVED_FLAGS.load(Ordering::Relaxed) & FLAGS == FLAGS,
        ),
        (
            "the breakpoint function ran with both flags clear",
            HANDLER_FLAGS.load(Ordering::Relaxed) & FLAGS == 0,
        ),
        (
            "both flags were set again after the breakpoint",
            flags_after & FLAGS == FLAGS,
        ),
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
