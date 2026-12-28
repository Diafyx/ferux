//! Test kernel: a breakpoint never lets another thread run, also when the turn of
//! the thread is over.
//!
//! While the main thread is alone, its turn ends, but no other thread can continue.
//! Then it turns interrupts off and starts a second thread. From then on, any place
//! that may switch threads would do it. The breakpoint must not be such a place, but
//! the first device interrupt after it must be one. This is checked with a lock held,
//! and with interrupts off without a lock. Logs each check, then reports the result to
//! QEMU.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::hint;
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use ferux_core::cpu::{self, gdt, idt, trigger};
use ferux_core::qemu::{self, Outcome};
use ferux_core::sync::SpinLock;
use ferux_core::{frames, paging, thread, timer};
use kernel::{error, info, log};

ferux_core::entry_point!(main);

/// How many ticks the main thread waits. A turn is much shorter.
const TICKS: u64 = 10;

static LOCK: SpinLock<()> = SpinLock::new(());

/// Whether the second thread had its turn.
static OTHER_RAN: AtomicBool = AtomicBool::new(false);

/// Whether the second thread still waits for its first turn.
static WAITING: AtomicBool = AtomicBool::new(false);

/// How many ticks interrupted the main thread in that time.
static MAIN_TICKS: AtomicU64 = AtomicU64::new(0);

fn on_tick() {
    let in_main = thread::current().is_some_and(|thread| thread.number() == 0);
    if !in_main {
        // On a slow machine, this can be before the closure has done anything.
        WAITING.store(false, Ordering::Relaxed);
    } else if WAITING.load(Ordering::Relaxed) {
        MAIN_TICKS.fetch_add(1, Ordering::Relaxed);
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
    thread::init().expect("threads are started only once, here");

    use_up_the_turn();
    let guard = LOCK.lock();
    break_with_another_thread("a breakpoint with a lock held does not switch");
    drop(guard);
    wait_for_the_other_thread();

    use_up_the_turn();
    cpu::disable_interrupts();
    break_with_another_thread("a breakpoint with interrupts off does not switch");
    cpu::enable_interrupts().expect("no lock is held");
    wait_for_the_other_thread();
    qemu::exit(Outcome::Success)
}

/// Waits until the turn of the main thread is over. No other thread is ready.
fn use_up_the_turn() {
    let start = timer::ticks();
    while timer::ticks() < start + TICKS {
        cpu::wait_for_interrupt();
    }
}

/// Starts another thread and runs a breakpoint. Interrupts must be off, so that the
/// timer does not switch first.
fn break_with_another_thread(name: &str) {
    OTHER_RAN.store(false, Ordering::Relaxed);
    MAIN_TICKS.store(0, Ordering::Relaxed);
    WAITING.store(true, Ordering::Relaxed);
    thread::spawn("other", || {
        WAITING.store(false, Ordering::Relaxed);
        OTHER_RAN.store(true, Ordering::Relaxed);
    })
    .expect("there is enough memory");
    let restored = trigger::breakpoint();
    check(name, restored && !OTHER_RAN.load(Ordering::Relaxed));
}

/// Waits without yielding, so only an interrupt can let the other thread run.
fn wait_for_the_other_thread() {
    while !OTHER_RAN.load(Ordering::Relaxed) {
        hint::spin_loop();
    }
    // The turn of the main thread was over, so it does not get a second tick.
    check(
        "the first device interrupt lets the other thread run",
        MAIN_TICKS.load(Ordering::Relaxed) <= 1,
    );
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
