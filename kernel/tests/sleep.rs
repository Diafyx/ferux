//! Test kernel: threads sleep for different times.
//!
//! Checks that a sleep takes at least the given time, that the threads wake in the
//! order of their times, that the idle thread runs while all of them sleep, that a
//! busy thread does not keep a sleeping one from waking, and that a sleep of no time
//! only lets the next thread run. Logs each check, then reports the result to QEMU.
//!
//! A thread that is never woken would make this kernel wait forever, so the test
//! runner would stop it at its time limit.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::hint;
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use core::time::Duration;

use ferux_core::cpu::{self, gdt, idt};
use ferux_core::qemu::{self, Outcome};
use ferux_core::thread::{self, WaitQueue};
use ferux_core::{frames, paging, timer};
use kernel::{error, info, log};

ferux_core::entry_point!(main);

/// How long each thread sleeps, in units of [`UNIT`]. The first one is started first.
const TIMES: [u32; 6] = [4, 1, 3, 5, 2, 3];

/// The smallest difference between two times, about 10 ticks.
const UNIT: Duration = Duration::from_millis(100);

/// The order of the threads is known only if all of them fall asleep within this many
/// ticks. Then two threads with different times wake at least 5 ticks apart.
const MOST_START_TICKS: u64 = 5;

/// How often to try that. A try takes about half a second.
const TRIES: u32 = 40;

/// The threads of a round wait here until all of them are started. So they fall asleep
/// at nearly the same time.
static GATE: WaitQueue = WaitQueue::new();
static OPEN: AtomicBool = AtomicBool::new(false);

/// How many threads of a round have come to their sleep.
static CAME: AtomicUsize = AtomicUsize::new(0);
/// How many threads of a round have slept.
static WOKEN: AtomicUsize = AtomicUsize::new(0);
/// The first tick of a round that stopped the idle thread after all threads came. So
/// all of them slept then. It is 0 before that.
static ALL_ASLEEP: AtomicU64 = AtomicU64::new(0);
/// How many ticks of a round stopped the idle thread.
static IDLE_TICKS: AtomicU64 = AtomicU64::new(0);

/// Set at the end of [`check_busy`].
static STOP: AtomicBool = AtomicBool::new(false);

fn on_tick() {
    if thread::current().is_none_or(|thread| thread.name() != "idle") {
        return;
    }
    IDLE_TICKS.fetch_add(1, Ordering::Relaxed);
    if CAME.load(Ordering::Relaxed) == TIMES.len() && ALL_ASLEEP.load(Ordering::Relaxed) == 0 {
        ALL_ASLEEP.store(timer::ticks(), Ordering::Relaxed);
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

    check_no_time();
    timer::init(Some(on_tick)).expect("the timer is started only once, here");
    check_order();
    check_busy();
    check("interrupts are on after a sleep", cpu::may_wait());
    qemu::exit(Outcome::Success)
}

/// A sleep of no time lets the next thread run and does not wait for a tick. The timer
/// does not run yet, so nothing else can let the other thread run.
fn check_no_time() {
    static RAN: AtomicBool = AtomicBool::new(false);
    thread::spawn("other", || RAN.store(true, Ordering::Relaxed)).expect("there is enough memory");
    check("nothing has run yet", !RAN.load(Ordering::Relaxed));
    thread::sleep(Duration::ZERO);
    check(
        "a sleep of no time lets another thread run",
        RAN.load(Ordering::Relaxed),
    );
}

/// Starts threads that sleep for [`TIMES`], until a round shows the order in which
/// they wake.
fn check_order() {
    for round in 1..=TRIES {
        OPEN.store(false, Ordering::Relaxed);
        CAME.store(0, Ordering::Relaxed);
        WOKEN.store(0, Ordering::Relaxed);
        ALL_ASLEEP.store(0, Ordering::Relaxed);
        IDLE_TICKS.store(0, Ordering::Relaxed);
        let threads = TIMES.map(|units| {
            thread::spawn("sleeper", move || sleep_once(units * UNIT))
                .expect("there is enough memory")
        });
        let start = timer::ticks();
        OPEN.store(true, Ordering::Relaxed);
        GATE.wake_all();
        // The thread that woke first is first here.
        let mut order = [0; TIMES.len()];
        for (thread, units) in threads.into_iter().zip(TIMES) {
            let (place, passed) = thread.join();
            if passed < units * UNIT {
                error!("asked for {:?}, slept {passed:?}", units * UNIT);
                check("a sleep takes at least the given time", false);
            }
            order[place] = units;
        }
        let all_asleep = ALL_ASLEEP.load(Ordering::Relaxed);
        // On a busy computer, a thread can start so late that the order is not known.
        if all_asleep == 0 || all_asleep - start > MOST_START_TICKS {
            continue;
        }
        info!("round {round}, order: {order:?}");
        check("every sleep takes at least the given time", true);
        check("the threads wake in the right order", order.is_sorted());
        // From the tick `all_asleep` until the first thread wakes.
        let least = 10 - MOST_START_TICKS;
        let idle = IDLE_TICKS.load(Ordering::Relaxed);
        info!("{idle} ticks stopped the idle thread");
        check("the idle thread runs while all others sleep", idle >= least);
        return;
    }
    check("all threads fall asleep in time", false);
}

/// Sleeps for `time` once the gate is open. Returns how many threads woke before this one, and by how much
/// the uptime has grown.
fn sleep_once(time: Duration) -> (usize, Duration) {
    GATE.wait_until(|| OPEN.load(Ordering::Relaxed).then_some(()));
    CAME.fetch_add(1, Ordering::Relaxed);
    let before = timer::uptime();
    thread::sleep(time);
    let place = WOKEN.fetch_add(1, Ordering::Relaxed);
    (place, timer::uptime() - before)
}

/// The main thread wakes also if another thread never gives up the CPU core.
fn check_busy() {
    let busy = thread::spawn("busy", || {
        while !STOP.load(Ordering::Relaxed) {
            hint::spin_loop();
        }
    })
    .expect("there is enough memory");
    let time = Duration::from_millis(50);
    let before = timer::uptime();
    thread::sleep(time);
    let passed = timer::uptime() - before;
    STOP.store(true, Ordering::Relaxed);
    busy.join();
    check("a thread wakes next to a busy one", passed >= time);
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
