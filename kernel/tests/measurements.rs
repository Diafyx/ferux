//! Test kernel: the measurements of stacks, of the time with interrupts off, and of the
//! context switch.
//!
//! Lets threads use known amounts of their stacks, and compares measured times with ones
//! that it takes itself inside of them. So no check depends on how fast the machine is.
//! Logs each check and the results, then reports the result to QEMU.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::hint;
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use ferux_core::cpu::{self, gdt, idt};
use ferux_core::measure::{self, StackUse};
use ferux_core::qemu::{self, Outcome};
use ferux_core::thread::{self, WaitQueue};
use ferux_core::{frames, paging, timer};
use kernel::{error, info, log};

ferux_core::entry_point!(main);

/// How many bytes of its stack the thread "deep" uses at least.
const DEEP: usize = 24 * 1024;

/// How often two threads yield to each other.
const YIELDS: u64 = 100;

/// How often a loop runs that keeps interrupts off.
const LOOPS: u32 = 100_000;

/// How many ticks a check waits for something that must happen. This is much longer
/// than it takes, also on a busy computer.
const LIMIT: u64 = 1_000;

/// Woken on every tick.
static ALARM: WaitQueue = WaitQueue::new();

/// If this is set, the next tick takes long, and stores its time in `SLOW_TICK`.
static SLOW: AtomicBool = AtomicBool::new(false);
static SLOW_TICK: AtomicU64 = AtomicU64::new(0);

fn on_tick() {
    if SLOW.swap(false, Ordering::Relaxed) {
        SLOW_TICK.store(slow_loop(), Ordering::Relaxed);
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
    thread::init().expect("threads are started only once, here");

    check_stacks();
    check_interrupts_off();
    check_switches();
    qemu::exit(Outcome::Success)
}

/// Threads that use more of their stacks give larger numbers.
fn check_stacks() {
    check("no thread has ended yet", measure::stack_use().count() == 0);
    let start =
        |bytes_used: fn()| thread::spawn("deep", bytes_used).expect("there is enough memory");
    // The second one uses the most.
    let handles = [
        start(use_stack::<{ DEEP / 2 }>),
        start(use_stack::<DEEP>),
        start(|| {}),
    ];
    let deepest = handles[1].number();
    thread::spawn("shallow", || {}).expect("there is enough memory");

    check(
        "all of them are measured",
        soon(|| measured("deep") == 3 && measured("shallow") == 1),
    );
    for entry in measure::stack_use() {
        log_stack(entry);
    }
    let [deep, shallow] = ["deep", "shallow"].map(|name| find(name).expect("it was measured"));
    check(
        "the deepest thread is named",
        deep.thread.number() == deepest,
    );
    check("its number has what it used", deep.bytes >= DEEP);
    check("a thread that does nothing uses less", shallow.bytes < DEEP);
    check("it uses something", shallow.bytes > 0);
}

/// Uses at least `N` bytes of the stack.
fn use_stack<const N: usize>() {
    hint::black_box(&mut [1_u8; N]);
}

/// The longest time covers both a loop with interrupts off and a handler.
fn check_interrupts_off() {
    let before = measure::take_interrupts_off();
    check("interrupts were off before", before.is_some());
    let time = cpu::without_interrupts(slow_loop);
    let measured = measure::take_interrupts_off();
    check(
        "the time of a loop is measured",
        measured.is_some_and(|times| times.longest >= time),
    );

    SLOW.store(true, Ordering::Relaxed);
    let done = soon(|| SLOW_TICK.load(Ordering::Relaxed) != 0);
    check("a slow tick has arrived", done);
    let time = SLOW_TICK.load(Ordering::Relaxed);
    let measured = measure::take_interrupts_off();
    check(
        "the time of a handler is measured",
        measured.is_some_and(|times| times.longest >= time),
    );

    let twice = cpu::without_interrupts(|| {
        measure::take_interrupts_off();
        measure::take_interrupts_off()
    });
    check("each time is returned once", twice.is_none());
}

/// Every switch is measured, also the first one to a new thread.
fn check_switches() {
    let partner = || (0..YIELDS).for_each(|_| thread::yield_now());
    measure::take_switches();
    let handle = thread::spawn("partner", partner).expect("there is enough memory");
    partner();
    handle.join();
    let switches = measure::take_switches().expect("there were switches");
    info!("Context switch: {switches}");
    // Each turn of the partner needs a switch to it and one away from it. It has one
    // turn more than it yields.
    check("every switch is measured", switches.count >= 2 * YIELDS);
    if let Some(times) = measure::take_interrupts_off() {
        info!("Interrupts off: {times}");
    }
}

/// Runs a loop, and returns how long it took.
fn slow_loop() -> u64 {
    let start = measure::now();
    for _ in 0..LOOPS {
        hint::spin_loop();
    }
    measure::now() - start
}

/// Returns the entry for the threads with this name.
fn find(name: &str) -> Option<StackUse> {
    measure::stack_use().find(|entry| entry.thread.name() == name)
}

/// Returns how many threads with this name were measured.
fn measured(name: &str) -> u64 {
    find(name).map_or(0, |entry| entry.threads)
}

fn log_stack(entry: StackUse) {
    let StackUse {
        thread,
        bytes,
        threads,
    } = entry;
    info!("Stack: {bytes} bytes in thread {thread}, the most of {threads}");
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
