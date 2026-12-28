//! Test kernel: a thread waits for the end of another one and gets its result.
//!
//! Checks threads that end before and after somebody waits for them, handles that
//! are dropped before and after the end, and that each result is dropped once. The
//! timer runs, so the main thread can be paused at any time. Logs each check, then
//! reports the result to QEMU.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::boxed::Box;
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use ferux_core::cpu::{self, gdt, idt};
use ferux_core::frames::{self, FRAME_SIZE};
use ferux_core::qemu::{self, Outcome};
use ferux_core::sync::SpinLock;
use ferux_core::thread::{self, JoinHandle, WaitQueue};
use ferux_core::{paging, timer};
use kernel::{error, info, log};

ferux_core::entry_point!(main);

/// How many groups of threads run in [`check_many`], and how large they are.
const GROUPS: u64 = 20;
const GROUP: u64 = 20;

/// How many ticks a check waits for something that must happen. This is much longer
/// than it takes, also on a busy computer.
const LIMIT: u64 = 1_000;

/// How many frames the stack of a thread has.
const STACK_FRAMES: usize = 64 * 1024 / FRAME_SIZE;

/// How many [`Value`]s were dropped, and the name of the thread that dropped the
/// last one.
static DROPPED: AtomicU64 = AtomicU64::new(0);
static DROPPED_BY_MAIN: AtomicBool = AtomicBool::new(false);

/// Threads wait at the gate until it is open.
static OPEN: AtomicBool = AtomicBool::new(false);
static GATE: WaitQueue = WaitQueue::new();

/// Woken on every tick.
static ALARM: WaitQueue = WaitQueue::new();

/// A result that counts when it is dropped. Its `drop` takes a lock and waits, which
/// the idle thread must never do.
struct Value(Box<u64>);

impl Drop for Value {
    fn drop(&mut self) {
        static LOCK: SpinLock<()> = SpinLock::new(());
        drop(LOCK.lock());
        thread::yield_now();
        let main = thread::current().is_some_and(|thread| thread.number() == 0);
        DROPPED_BY_MAIN.store(main, Ordering::Relaxed);
        DROPPED.fetch_add(1, Ordering::Relaxed);
    }
}

fn on_tick() {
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

    let free = check_many();
    check_join(free);
    check_dropped_handles(free);
    qemu::exit(Outcome::Success)
}

/// Threads wait for each other in a row, and all memory is free again after each
/// group. Returns how many frames are free then.
fn check_many() -> usize {
    // The heap keeps the frames of small blocks. This group is larger than the
    // others, so they need no more frames than it has left behind.
    let count = GROUP + 2;
    let (mut right, held) = run_group(count);
    let free = held + count as usize * STACK_FRAMES;
    let mut freed = soon(|| frames::counts().free == free);
    for _ in 0..GROUPS {
        right &= run_group(GROUP).0;
        freed &= soon(|| frames::counts().free == free);
    }
    check("every sum is right", right);
    check("all memory is free again after each group", freed);
    free
}

/// Starts `count` threads. Each one waits for the end of the one before and adds its
/// number to the result. Returns whether the sum is right, and how many frames were
/// free while all threads had their memory.
fn run_group(count: u64) -> (bool, usize) {
    OPEN.store(false, Ordering::Relaxed);
    let mut last: Option<JoinHandle<u64>> = None;
    for number in 0..count {
        let before = last.take();
        let handle = thread::spawn("sum", move || {
            GATE.wait_until(|| OPEN.load(Ordering::Relaxed).then_some(()));
            number + before.map_or(0, JoinHandle::join)
        });
        last = Some(handle.expect("there is enough memory"));
    }
    let held = frames::counts().free;
    OPEN.store(true, Ordering::Relaxed);
    GATE.wake_all();
    let sum = last.map(JoinHandle::join);
    (sum == Some((0..count).sum()), held)
}

/// A result arrives if the thread ends before or after the wait begins. `free` is the
/// number of free frames without other threads.
fn check_join(free: usize) {
    let early = thread::spawn("early", || Value(Box::new(1))).expect("there is enough memory");
    info!("{early:?}");
    check("a thread ends although nobody waits", all_freed(free));
    let value = early.join();
    check("its result is still there", *value.0 == 1);
    check("the result is not dropped yet", dropped() == 0);
    drop(value);
    check("the result is dropped once", dropped() == 1);

    let begin = timer::ticks();
    let late = thread::spawn("late", || {
        let end = timer::ticks() + 3;
        ALARM.wait_until(|| (timer::ticks() >= end).then_some(()));
        Value(Box::new(2))
    });
    let value = late.expect("there is enough memory").join();
    check("a result arrives later", *value.0 == 2);
    check("the wait lasts until then", timer::ticks() >= begin + 3);
    drop(value);
    check("this result is dropped once too", dropped() == 2);
}

/// A result that nobody wants is dropped once: by the thread if the handle is gone at
/// its end, and otherwise together with the handle. `free` is as in [`check_join`].
fn check_dropped_handles(free: usize) {
    OPEN.store(false, Ordering::Relaxed);
    let handle = thread::spawn("first handle", || {
        GATE.wait_until(|| OPEN.load(Ordering::Relaxed).then_some(()));
        Value(Box::new(3))
    });
    drop(handle.expect("there is enough memory"));
    check("a thread runs on without its handle", dropped() == 2);
    OPEN.store(true, Ordering::Relaxed);
    GATE.wake_all();
    check("the thread drops its result", soon(|| dropped() == 3));
    check(
        "not the main thread",
        !DROPPED_BY_MAIN.load(Ordering::Relaxed),
    );
    check("the thread has ended", all_freed(free));

    let handle = thread::spawn("first thread", || Value(Box::new(4)));
    check("the next thread has ended", all_freed(free));
    check("its result waits for the handle", dropped() == 3);
    drop(handle.expect("there is enough memory"));
    check("it is dropped with the handle", dropped() == 4);
    check(
        "by the main thread",
        DROPPED_BY_MAIN.load(Ordering::Relaxed),
    );
}

/// Waits until no stack of a thread is in use any more. The heap may have taken a few
/// frames since `free` was counted, but fewer than one stack has.
fn all_freed(free: usize) -> bool {
    soon(|| frames::counts().free + STACK_FRAMES > free)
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

fn dropped() -> u64 {
    DROPPED.load(Ordering::Relaxed)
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
