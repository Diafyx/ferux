//! Test kernel: threads share a mutex.
//!
//! Several threads change one value and let others run in the middle of each change.
//! One thread holds the mutex while it waits for the timer. Threads get the mutex in
//! the order in which they asked for it. Logs each check, then reports the result to
//! QEMU.
//!
//! A missed wakeup would make this kernel wait forever, so the test runner would stop
//! it at its time limit.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::mem;
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use ferux_core::cpu::{self, gdt, idt};
use ferux_core::qemu::{self, Outcome};
use ferux_core::sync::{Mutex, SpinLock};
use ferux_core::thread::{self, WaitQueue};
use ferux_core::{frames, paging, timer};
use kernel::{error, info, log};

ferux_core::entry_point!(main);

/// How many threads change the shared value, and how often each of them does.
const THREADS: u64 = 4;
const ROUNDS: u64 = 10_000;

/// How many ticks the main thread waits while it holds the mutex.
const HELD_TICKS: u64 = 10;

/// How many threads ask for the mutex one after the other.
const LINE: usize = 5;

/// How many ticks a check waits for something that must happen. This is much longer
/// than it takes, also on a busy computer.
const LIMIT: u64 = 1_000;

/// Woken on every tick.
static ALARM: WaitQueue = WaitQueue::new();

/// How many ticks stopped the idle thread.
static IDLE_TICKS: AtomicU64 = AtomicU64::new(0);

/// How many threads are about to ask for the mutex in [`check_order`].
static ASKING: AtomicUsize = AtomicUsize::new(0);

/// The numbers of threads, in the order in which they got the mutex.
struct Order {
    threads: [usize; LINE],
    count: usize,
}

fn on_tick() {
    if thread::current().is_some_and(|thread| thread.name() == "idle") {
        IDLE_TICKS.fetch_add(1, Ordering::Relaxed);
    }
    ALARM.wake_all();
}

fn main() -> ! {
    log::init();
    gdt::init().expect("the GDT is loaded only once, here");
    idt::init(log::report_breakpoint).expect("the IDT is loaded only once, here");
    frames::init().expect("the memory map has usable memory");
    paging::init().expect("the page tables are switched only once, here");
    timer::init(Some(on_tick)).expect("the timer is started only once, here");
    cpu::enable_interrupts().expect("the IDT is loaded and no lock is held");
    check("timer ticks arrive", timer::wait_for_tick());
    thread::init().expect("threads are started only once, here");

    check_sum();
    check_others_run();
    check_order();
    check_unlock_without_interrupts();
    check_forgotten_guard();
    qemu::exit(Outcome::Success)
}

/// Every thread reads the value, lets the others run, and then writes the new one. If
/// two threads had the mutex at the same time, changes would be lost.
fn check_sum() {
    static SUM: Mutex<u64> = Mutex::new(0);
    static INSIDE: AtomicU64 = AtomicU64::new(0);
    static NEVER_TWO: AtomicBool = AtomicBool::new(true);
    let threads = [(); THREADS as usize].map(|()| {
        let thread = thread::spawn("adder", || {
            for _ in 0..ROUNDS {
                let mut sum = SUM.lock();
                if INSIDE.fetch_add(1, Ordering::Relaxed) != 0 {
                    NEVER_TWO.store(false, Ordering::Relaxed);
                }
                let old = *sum;
                thread::yield_now();
                *sum = old + 1;
                INSIDE.fetch_sub(1, Ordering::Relaxed);
            }
        });
        thread.expect("there is enough memory")
    });
    for thread in threads {
        thread.join();
    }
    let sum = *SUM.lock();
    info!("{THREADS} threads added 1 {ROUNDS} times each: {sum}");
    check("no change is lost", sum == THREADS * ROUNDS);
    check(
        "two threads never have the mutex",
        NEVER_TWO.load(Ordering::Relaxed),
    );
}

/// While the main thread holds the mutex and waits, another thread works, a second one
/// waits for the mutex, and ticks arrive.
fn check_others_run() {
    static HELD: Mutex<u64> = Mutex::new(0);
    static STEPS: AtomicU64 = AtomicU64::new(0);
    static STOP: AtomicBool = AtomicBool::new(false);
    static REFUSED: AtomicBool = AtomicBool::new(false);
    static ENTERED: AtomicBool = AtomicBool::new(false);

    let mut held = HELD.lock();
    check("interrupts are on while it is held", cpu::may_wait());
    check("its own thread cannot take it", HELD.try_lock().is_none());
    let worker = thread::spawn("worker", || {
        while !STOP.load(Ordering::Relaxed) {
            STEPS.fetch_add(1, Ordering::Relaxed);
        }
    })
    .expect("there is enough memory");
    let waiting = thread::spawn("waiting", || {
        REFUSED.store(HELD.try_lock().is_none(), Ordering::Relaxed);
        let value = *HELD.lock();
        ENTERED.store(true, Ordering::Relaxed);
        value
    })
    .expect("there is enough memory");
    check(
        "another thread cannot take it",
        soon(|| REFUSED.load(Ordering::Relaxed)),
    );
    let (steps, ticks) = (STEPS.load(Ordering::Relaxed), timer::ticks());
    ALARM.wait_until(|| (timer::ticks() >= ticks + HELD_TICKS).then_some(()));
    check("ticks arrive while it is held", true);
    let worked = soon(|| STEPS.load(Ordering::Relaxed) > steps);
    check("another thread runs while it is held", worked);
    check(
        "the thread that waits does not get it",
        !ENTERED.load(Ordering::Relaxed),
    );
    *held = 7;
    drop(held);
    check("the waiting thread sees the change", waiting.join() == 7);
    STOP.store(true, Ordering::Relaxed);
    worker.join();
}

/// Threads ask for the mutex one after the other while the main thread holds it.
fn check_order() {
    static ORDER: Mutex<Order> = Mutex::new(Order {
        threads: [0; LINE],
        count: 0,
    });
    let order = ORDER.lock();
    let threads = core::array::from_fn::<_, LINE, _>(|number| {
        let thread = thread::spawn("in line", move || {
            ASKING.fetch_add(1, Ordering::Relaxed);
            let mut order = ORDER.lock();
            let count = order.count;
            order.threads[count] = number;
            // The other threads can run here, but they must not get ahead.
            thread::yield_now();
            order.count = count + 1;
        });
        let asking = soon(|| ASKING.load(Ordering::Relaxed) == number + 1);
        check("the next thread asks", asking);
        // The idle thread runs only if no other thread can. So the new one waits.
        let idle = IDLE_TICKS.load(Ordering::Relaxed);
        let waits = soon(|| IDLE_TICKS.load(Ordering::Relaxed) > idle);
        check("it waits", waits);
        thread.expect("there is enough memory")
    });
    drop(order);
    // Nobody has the mutex yet who could unlock it, but it is not free.
    check("it is handed over at once", ORDER.try_lock().is_none());
    // The main thread is behind all others now.
    let order = ORDER.lock();
    info!("the order is {:?}", &order.threads[..order.count]);
    let in_order = order.threads.iter().copied().eq(0..LINE);
    check("the main thread is the last one", order.count == LINE);
    check("the threads get it in their order", in_order);
    drop(order);
    for thread in threads {
        thread.join();
    }
}

/// A guard may be dropped while a spin lock is held. This wakes the next thread too.
fn check_unlock_without_interrupts() {
    static VALUE: Mutex<u64> = Mutex::new(0);
    static SPIN: SpinLock<()> = SpinLock::new(());
    static STARTED: AtomicBool = AtomicBool::new(false);
    let value = VALUE.lock();
    let thread = thread::spawn("next", || {
        STARTED.store(true, Ordering::Relaxed);
        *VALUE.lock() = 1;
    })
    .expect("there is enough memory");
    let started = soon(|| STARTED.load(Ordering::Relaxed));
    check("another thread asks for it", started);
    let idle = IDLE_TICKS.load(Ordering::Relaxed);
    let waits = soon(|| IDLE_TICKS.load(Ordering::Relaxed) > idle);
    check("the other thread waits", waits);
    let spin = SPIN.lock();
    drop(value);
    drop(spin);
    thread.join();
    check(
        "it can be unlocked with a spin lock held",
        *VALUE.lock() == 1,
    );
}

/// A guard that is never dropped keeps the mutex locked, also after its thread.
fn check_forgotten_guard() {
    static LOST: Mutex<()> = Mutex::new(());
    thread::spawn("forgetful", || mem::forget(LOST.lock()))
        .expect("there is enough memory")
        .join();
    // The new thread gets the slot of the old one in the table of threads.
    let taken = thread::spawn("later", || LOST.try_lock().is_some())
        .expect("there is enough memory")
        .join();
    check("a forgotten guard keeps it locked", !taken);
}

/// Lets other threads run until `check` is true. Returns whether that happened within
/// [`LIMIT`].
fn soon(check: impl Fn() -> bool) -> bool {
    let end = timer::ticks() + LIMIT;
    ALARM.wait_until(|| {
        let done = check();
        (done || timer::ticks() >= end).then_some(done)
    })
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
