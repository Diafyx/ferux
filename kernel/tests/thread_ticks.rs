//! Test kernel: timer interrupts arrive while threads switch all the time.
//!
//! Two threads and the main thread do nothing but let the next one run, until
//! enough ticks have arrived. An interrupt can come right before a switch, right
//! after it, or as the first thing on a new stack. Each thread compares its own
//! values after every switch, and checks that interrupts are on. If the ticks stop,
//! the runner ends the test after its time limit. Logs each check, then reports the
//! result to QEMU.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::array;
use core::hint::black_box;
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicU64, Ordering};

use ferux_core::cpu::{self, gdt, idt};
use ferux_core::qemu::{self, Outcome};
use ferux_core::{frames, paging, thread, timer};
use kernel::{error, info, log};

ferux_core::entry_point!(main);

/// How many ticks the threads wait for. QEMU without hardware acceleration
/// delivers few of them, because interrupts are on only for short moments here.
const TICKS: u64 = 20;

/// How many turns each thread has at least, also on a slow machine.
const TURNS: u64 = 1_000;

/// How many threads have ended.
static ENDED: AtomicU64 = AtomicU64::new(0);

/// How many turns the two threads had together.
static OTHER_TURNS: AtomicU64 = AtomicU64::new(0);

fn main() -> ! {
    log::init();
    gdt::init().expect("the GDT is loaded only once, here");
    idt::init(log::report_breakpoint).expect("the IDT is loaded only once, here");
    frames::init().expect("the memory map has usable memory");
    paging::init().expect("the page tables are switched only once, here");
    timer::init(None).expect("the timer is started only once, here");
    cpu::enable_interrupts().expect("the IDT is loaded and no lock is held");
    thread::init().expect("threads are started only once, here");

    for _ in 0..2 {
        let result = thread::spawn("worker", || {
            let turns = take_turns();
            OTHER_TURNS.fetch_add(turns, Ordering::Relaxed);
            ENDED.fetch_add(1, Ordering::Relaxed);
        });
        check("a thread starts", result.is_ok());
    }
    let turns = take_turns();
    while ENDED.load(Ordering::Relaxed) < 2 {
        thread::yield_now();
    }
    let others = OTHER_TURNS.load(Ordering::Relaxed);
    info!("turns: {turns} of main, {others} of the others");
    check("interrupts are still on", cpu::may_wait());
    check("ticks still arrive", timer::wait_for_tick());
    qemu::exit(Outcome::Success)
}

/// Lets the next thread run, until enough ticks and turns are done. Returns the
/// number of turns.
fn take_turns() -> u64 {
    let thread = thread::current().expect("threads are started");
    // More values than there are registers, so some wait on the stack.
    let expected: [u64; 32] = array::from_fn(|n| thread.number() * 100 + n as u64);
    let values = black_box(expected);
    let mut turns = 0;
    while turns < TURNS || timer::ticks() < TICKS {
        thread::yield_now();
        turns += 1;
        if *black_box(&values) != expected || thread::current() != Some(thread) {
            check("a thread keeps its values", false);
        }
        if !cpu::may_wait() {
            check("interrupts are on after a switch", false);
        }
    }
    turns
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
