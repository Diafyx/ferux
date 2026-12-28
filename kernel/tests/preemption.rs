//! Test kernel: the timer pauses threads that never give up the CPU core.
//!
//! Three threads and the main thread run in a loop that never yields and never
//! writes to the log. Each of them must get at least 10 turns, also the ones that the
//! timer started. The test does not compare the numbers of turns: QEMU can deliver
//! late ticks one right after the other, and a turn is then very short. If a thread
//! never gets its turns, the runner ends the test after its time limit. Logs each
//! check, then reports the result to QEMU.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::hint;
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicU64, Ordering};

use ferux_core::cpu::{self, gdt, idt};
use ferux_core::qemu::{self, Outcome};
use ferux_core::{frames, paging, thread, timer};
use kernel::{error, info, log};

ferux_core::entry_point!(main);

/// How many threads run in the loop, with the main thread.
const THREADS: usize = 4;

/// How many turns each of them gets at least.
const TURNS: u64 = 10;

/// The turns of each thread so far, by its number.
static COUNTS: [AtomicU64; THREADS] = [const { AtomicU64::new(0) }; THREADS];

/// The number of the thread that was in the loop last.
static LAST: AtomicU64 = AtomicU64::new(u64::MAX);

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

    // Nothing here writes to the log, because that would let the next thread run.
    // So only the timer can start the threads.
    for _ in 1..THREADS {
        thread::spawn("loop", || {
            // If the end-of-interrupt were missing, no tick would arrive here.
            check("ticks arrive in a new thread", timer::wait_for_tick());
            take_turns();
            ENDED.fetch_add(1, Ordering::Relaxed);
        })
        .expect("there is enough memory");
    }
    take_turns();
    while ENDED.load(Ordering::Relaxed) < THREADS as u64 - 1 {
        hint::spin_loop();
    }
    info!("turns: {COUNTS:?}");
    check("ticks still arrive", timer::wait_for_tick());
    qemu::exit(Outcome::Success)
}

/// Runs until every thread had enough turns. This thread has a new turn when another
/// one was in the loop since it looked last.
fn take_turns() {
    let thread = thread::current().expect("threads are started");
    let number = thread.number();
    // Thread 1 is the idle thread, which gets no turn here.
    let index = number.saturating_sub(1) as usize;
    while COUNTS
        .iter()
        .any(|count| count.load(Ordering::Relaxed) < TURNS)
    {
        if LAST.swap(number, Ordering::Relaxed) != number {
            COUNTS[index].fetch_add(1, Ordering::Relaxed);
        }
        if thread::current() != Some(thread) {
            check("a thread sees itself as the running one", false);
        }
        // The second call is refused if a handler still counts as running.
        if !cpu::may_wait() || cpu::enable_interrupts().is_err() {
            check("a thread continues outside of the handler", false);
        }
        hint::spin_loop();
    }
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
