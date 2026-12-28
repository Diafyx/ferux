//! Test kernel: the timer handler and the main code log at the same time.
//!
//! The tick function logs a line on each of the first ticks, while the main
//! code logs lines in a loop, with a short pause after each line. Both take
//! the serial and console locks. If a
//! tick could arrive while the main code holds a lock, the tick function
//! would wait for it forever, and the runner would stop the test after its
//! time limit. The test passes once the tick function has logged
//! `LOGGED_TICKS` lines. It fails if the tick function can turn interrupts on.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::panic::PanicInfo;
use core::sync::atomic::{AtomicU64, Ordering};

use ferux_core::cpu::{self, gdt, idt};
use ferux_core::qemu::{self, Outcome};
use ferux_core::{frames, paging, timer};
use kernel::{info, log};

ferux_core::entry_point!(main);

/// The number of ticks that log a line.
const LOGGED_TICKS: u64 = 20;

/// The length of the pause after each main line, in loops of a few
/// instructions: a few milliseconds in QEMU without hardware acceleration.
const PAUSE_LOOPS: u32 = 10_000;

/// The lines that the tick function has logged.
static TICK_LINES: AtomicU64 = AtomicU64::new(0);

fn on_tick() {
    if cpu::enable_interrupts() != Err(cpu::EnableError::InHandler) {
        kernel::error!("failed: enable is refused in the tick function");
        qemu::exit(Outcome::Failure);
    }
    let line = TICK_LINES.load(Ordering::Relaxed);
    if line < LOGGED_TICKS {
        info!("tick line {line}");
        TICK_LINES.store(line + 1, Ordering::Relaxed);
    }
}

fn main() -> ! {
    log::init();
    gdt::init().expect("the GDT is loaded only once, here");
    idt::init(log::report_breakpoint).expect("the IDT is loaded only once, here");
    frames::init().expect("the memory map has usable memory");
    paging::init().expect("the page tables are switched only once, here");
    timer::init(Some(on_tick)).expect("the timer is started only once, here");
    cpu::enable_interrupts().expect("the IDT is loaded and no lock is held");

    let mut line = 0u64;
    while TICK_LINES.load(Ordering::Relaxed) < LOGGED_TICKS {
        info!("main line {line}");
        line += 1;
        // Busy-wait for a moment without I/O. In QEMU without hardware
        // acceleration, only a few ticks arrive in each second while the
        // code writes log lines without a pause.
        for _ in 0..PAUSE_LOOPS {
            core::hint::spin_loop();
        }
    }
    info!("ok: {LOGGED_TICKS} tick lines and {line} main lines");
    qemu::exit(Outcome::Success)
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, log::report_panic)
}
