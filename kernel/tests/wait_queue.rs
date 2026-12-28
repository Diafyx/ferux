//! Test kernel: threads wait for events and are woken.
//!
//! Passes many items from one thread to another through a small buffer, wakes a
//! thread from the timer interrupt while the idle thread runs, and checks that the
//! idle thread frees the memory of threads that have ended. Logs each check, then
//! reports the result to QEMU.
//!
//! A missed event would make this kernel wait forever, so the test runner would
//! stop it at its time limit.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::hint;
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use ferux_core::cpu::{self, gdt, idt};
use ferux_core::frames::{self, FRAME_SIZE};
use ferux_core::qemu::{self, Outcome};
use ferux_core::sync::SpinLock;
use ferux_core::thread::{self, WaitQueue};
use ferux_core::{paging, timer};
use kernel::{error, info, log};

ferux_core::entry_point!(main);

/// How many items go through the buffer.
const ITEMS: u64 = 10_000;

/// How often the timer wakes the main thread.
const ALARMS: u32 = 20;

/// How often [`check_late_event`] loops with interrupts off. This takes longer than
/// a tick, so the next tick is due when the loop ends.
const LATE_LOOPS: u32 = 2_000_000;

/// How many threads wait for the same event.
const WAITING: u64 = 3;

/// How many ticks a check waits for something that must happen. This is much longer
/// than it takes, also on a busy computer.
const LIMIT: u64 = 1_000;

/// How many frames the stack of a thread has.
const STACK_FRAMES: usize = 64 * 1024 / FRAME_SIZE;

/// Up to four items, the oldest first.
struct Buffer {
    items: [u64; 4],
    count: usize,
}

static BUFFER: SpinLock<Buffer> = SpinLock::new(Buffer {
    items: [0; 4],
    count: 0,
});

/// Threads that wait for room in the buffer, and for an item.
static ROOM: WaitQueue = WaitQueue::new();
static ITEM: WaitQueue = WaitQueue::new();

/// Woken on every tick.
static ALARM: WaitQueue = WaitQueue::new();

/// If `LATE_DUE` is set, the next tick causes the event `LATE_HAPPENED`, once.
static LATE_DUE: AtomicBool = AtomicBool::new(false);
static LATE_HAPPENED: AtomicBool = AtomicBool::new(false);
static LATE: WaitQueue = WaitQueue::new();

/// How many ticks stopped the idle thread, and how many stopped another one.
static IDLE_TICKS: AtomicU64 = AtomicU64::new(0);
static BUSY_TICKS: AtomicU64 = AtomicU64::new(0);

/// The threads of [`check_wake_all`] wait until this is set.
static OPEN: AtomicBool = AtomicBool::new(false);
static GATE: WaitQueue = WaitQueue::new();
/// How often a check failed at the gate, and how many threads have passed it.
static REFUSED: AtomicU64 = AtomicU64::new(0);
static PASSED: AtomicU64 = AtomicU64::new(0);

fn on_tick() {
    let idle = thread::current().is_some_and(|thread| thread.name() == "idle");
    let ticks = if idle { &IDLE_TICKS } else { &BUSY_TICKS };
    ticks.fetch_add(1, Ordering::Relaxed);
    if LATE_DUE.swap(false, Ordering::Relaxed) {
        LATE_HAPPENED.store(true, Ordering::Relaxed);
        LATE.wake_one();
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
    check("ticks wake nobody before `init`", timer::wait_for_tick());
    thread::init().expect("threads are started only once, here");

    check("an empty queue wakes nobody", !GATE.wake_one());
    check_items();
    check_late_event();
    check_idle();
    check_wake_all();
    check_memory();
    qemu::exit(Outcome::Success)
}

/// Another thread sends the numbers from 0, and this one receives them. The buffer
/// is so small that both have to wait again and again.
fn check_items() {
    thread::spawn("sender", || {
        for item in 0..ITEMS {
            ROOM.wait_until(|| BUFFER.lock().push(item));
            ITEM.wake_one();
        }
    })
    .expect("there is enough memory");
    let mut in_order = true;
    for expected in 0..ITEMS {
        let item = ITEM.wait_until(|| BUFFER.lock().pop());
        ROOM.wake_one();
        in_order &= item == expected;
    }
    check("every item arrives once and in order", in_order);
    check("the buffer is empty", BUFFER.lock().count == 0);
}

/// An event that comes right after the check has failed still wakes the thread. A
/// tick is due at that moment, and nothing wakes the thread a second time.
fn check_late_event() {
    LATE.wait_until(|| {
        if LATE_HAPPENED.load(Ordering::Relaxed) {
            return Some(());
        }
        LATE_DUE.store(true, Ordering::Relaxed);
        for _ in 0..LATE_LOOPS {
            hint::spin_loop();
        }
        None
    });
    check("an event right after the check is not missed", true);
}

/// While the main thread waits for a tick, only the idle thread can run. Interrupts
/// are off from the first check to the wait, and again when the thread is woken. So
/// the thread must see exactly the next tick.
fn check_idle() {
    let before = IDLE_TICKS.load(Ordering::Relaxed);
    let mut at_once = true;
    for _ in 0..ALARMS {
        let mut start = None;
        at_once &= ALARM.wait_until(|| {
            let now = timer::ticks();
            let start = *start.get_or_insert(now);
            (now > start).then_some(now == start + 1)
        });
    }
    let idle = IDLE_TICKS.load(Ordering::Relaxed) - before;
    check("a woken thread replaces the idle thread at once", at_once);
    info!("{idle} of {ALARMS} ticks stopped the idle thread");
    check(
        "the idle thread runs while all others wait",
        idle >= u64::from(ALARMS),
    );
    check("interrupts are on after a wait", cpu::may_wait());
}

/// Several threads wait for the same event, and one call wakes all of them.
fn check_wake_all() {
    for _ in 0..WAITING {
        thread::spawn("waiting", || {
            GATE.wait_until(|| {
                if OPEN.load(Ordering::Relaxed) {
                    return Some(());
                }
                // Interrupts stay off until this thread waits. So whoever sees the
                // new number knows that it does.
                REFUSED.fetch_add(1, Ordering::Relaxed);
                None
            });
            PASSED.fetch_add(1, Ordering::Relaxed);
        })
        .expect("there is enough memory");
    }
    let refused = |count| soon(|| REFUSED.load(Ordering::Relaxed) == count);
    check("all threads reach the gate", refused(WAITING));
    check("all of them wait", GATE.wake_all());
    check("all of them check again", refused(2 * WAITING));
    check(
        "a thread waits again if its check fails",
        PASSED.load(Ordering::Relaxed) == 0,
    );
    OPEN.store(true, Ordering::Relaxed);
    check("all threads are woken", GATE.wake_all());
    check(
        "all threads go on",
        soon(|| PASSED.load(Ordering::Relaxed) == WAITING),
    );
    check("nobody waits any more", !GATE.wake_all());
}

/// The idle thread frees the memory of a thread that has ended.
fn check_memory() {
    static END: AtomicBool = AtomicBool::new(false);
    // This also frees the threads that have ended before.
    thread::spawn("short", || {
        ALARM.wait_until(|| END.load(Ordering::Relaxed).then_some(()));
    })
    .expect("there is enough memory");
    let during = frames::counts().free;
    END.store(true, Ordering::Relaxed);
    let freed = soon(|| frames::counts().free >= during + STACK_FRAMES);
    info!("free frames: {during}, then {}", frames::counts().free);
    check("the idle thread frees the memory", freed);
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

impl Buffer {
    /// Adds an item. Returns `None` if there is no room.
    fn push(&mut self, item: u64) -> Option<()> {
        *self.items.get_mut(self.count)? = item;
        self.count += 1;
        Some(())
    }

    /// Takes the oldest item.
    fn pop(&mut self) -> Option<u64> {
        self.count = self.count.checked_sub(1)?;
        let item = self.items[0];
        self.items.rotate_left(1);
        Some(item)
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
