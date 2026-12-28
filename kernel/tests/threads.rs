//! Test kernel: threads take turns in a fixed order.
//!
//! Checks when threads can be started, the order of the turns, the numbers and the
//! names of the threads, and that a closure is always dropped. This kernel does not
//! start the timer, so the order is the same in every run. Logs each check, then
//! reports the result to QEMU.
//!
//! The last check must panic: a handler must not let another thread run.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::vec::Vec;
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use ferux_core::cpu::idt::Frame;
use ferux_core::cpu::{self, gdt, idt, trigger};
use ferux_core::qemu::{self, Outcome};
use ferux_core::sync::SpinLock;
use ferux_core::thread::{self, InitError, SpawnError, Thread};
use ferux_core::{frames, paging};
use kernel::{error, info, log};

ferux_core::entry_point!(main);

/// The numbers of the threads, in the order of their turns.
static TURNS: SpinLock<Vec<u64>> = SpinLock::new(Vec::new());

/// What [`thread::current`] returned in a thread.
static SEEN: SpinLock<Option<Thread>> = SpinLock::new(None);

/// How many [`Value`]s were dropped.
static DROPPED: AtomicU64 = AtomicU64::new(0);

/// Set when every other check has passed.
static LAST_CHECK: AtomicBool = AtomicBool::new(false);

/// A value that counts when it is dropped.
struct Value;

impl Drop for Value {
    fn drop(&mut self) {
        DROPPED.fetch_add(1, Ordering::Relaxed);
    }
}

fn on_breakpoint(_frame: &Frame) {
    if LAST_CHECK.load(Ordering::Relaxed) {
        thread::yield_now();
    }
}

fn main() -> ! {
    log::init();
    gdt::init().expect("the GDT is loaded only once, here");
    idt::init(on_breakpoint).expect("the IDT is loaded only once, here");
    frames::init().expect("the memory map has usable memory");
    // No device interrupt arrives, because all of them are masked.
    cpu::enable_interrupts().expect("the IDT is loaded and no lock is held");

    check(
        "threads need Ferux's own page tables",
        thread::init() == Err(InitError::PageTablesNotSwitched),
    );
    paging::init().expect("the page tables are switched only once, here");
    let value = Value;
    check(
        "no thread starts before `init`",
        thread::spawn("early", move || drop(value)).err() == Some(SpawnError::NotStarted),
    );
    check("its closure is dropped", dropped() == 1);
    check("no thread is running", thread::current().is_none());
    thread::yield_now();
    check("yielding without threads returns", cpu::may_wait());

    check("threads are started", thread::init() == Ok(()));
    check(
        "threads are started only once",
        thread::init() == Err(InitError::AlreadyInitialized),
    );
    check("this is the main thread", is_main());
    thread::yield_now();
    check("yielding alone returns", cpu::may_wait() && is_main());

    check_order();
    check_names();
    check_ends();

    LAST_CHECK.store(true, Ordering::Relaxed);
    trigger::breakpoint();
    error!("failed: a handler must not yield");
    qemu::exit(Outcome::Failure)
}

/// Three threads and the main thread take four turns each.
fn check_order() {
    // Number 1 is the idle thread.
    for expected in 2..=4 {
        let result = thread::spawn("turns", || {
            let _value = Value;
            for _ in 0..4 {
                take_turn();
            }
        });
        let number = result.map(|handle| handle.number());
        check("a thread gets the next number", number == Ok(expected));
    }
    check("a new thread waits for its turn", TURNS.lock().is_empty());
    for _ in 0..4 {
        take_turn();
    }
    check("this is the main thread again", is_main());
    let round: [u64; 4] = [0, 2, 3, 4];
    check(
        "the threads took turns in a fixed order",
        *TURNS.lock() == [round; 4].concat(),
    );
    check("no closure has ended", dropped() == 1);
    // In this round, the three threads end.
    thread::yield_now();
    check("each closure has ended once", dropped() == 4);
    thread::yield_now();
    check("ended threads get no turn", TURNS.lock().len() == 16);
}

/// Adds the number of this thread to [`TURNS`], and lets the next one run.
fn take_turn() {
    let number = thread::current().expect("threads are started").number();
    TURNS.lock().push(number);
    thread::yield_now();
}

/// A thread sees its own number and name, and a long name is cut.
fn check_names() {
    let longest = "a name with thirty-two bytes, ok";
    // The last character has two bytes, and only one of them would fit.
    let too_long = "a name with thirty-three bytes,é";
    for (name, stored) in [
        ("worker", "worker"),
        (longest, longest),
        (too_long, "a name with thirty-three bytes,"),
    ] {
        let result = thread::spawn(name, || *SEEN.lock() = thread::current());
        let number = result.map(|handle| handle.number());
        thread::yield_now();
        let seen = SEEN.lock().take().expect("the thread had its turn");
        info!("thread {seen}");
        check("a thread knows its number", number == Ok(seen.number()));
        check("a thread knows its name", seen.name() == stored);
    }
    check("the main thread is still thread 0", is_main());
}

/// A thread can start another one, and can end with interrupts off.
fn check_ends() {
    TURNS.lock().clear();
    let parent = thread::spawn("parent", || {
        let child = thread::spawn("child", take_turn);
        check("a thread can start a thread", child.is_ok());
        take_turn();
    });
    let parent = parent.expect("there is enough memory").number();
    // The first turn of the parent, then that of the child.
    thread::yield_now();
    thread::yield_now();
    check(
        "the new thread runs after the one that started it",
        *TURNS.lock() == [parent, parent + 1],
    );

    let result = thread::spawn("interrupts off", || {
        check("a thread starts with interrupts on", cpu::may_wait());
        cpu::disable_interrupts();
    });
    check("one more thread starts", result.is_ok());
    thread::yield_now();
    check("interrupts are on in the main thread", cpu::may_wait());
}

fn dropped() -> u64 {
    DROPPED.load(Ordering::Relaxed)
}

/// Whether this is the main thread.
fn is_main() -> bool {
    thread::current().is_some_and(|thread| thread.number() == 0 && thread.name() == "main")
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
        let expected = info.message().as_str().is_some_and(|message| {
            message.starts_with("a thread must not yield") && LAST_CHECK.load(Ordering::Relaxed)
        });
        qemu::exit(if expected {
            Outcome::Success
        } else {
            Outcome::Failure
        })
    })
}
