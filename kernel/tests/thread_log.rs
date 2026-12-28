//! Test kernel: several threads write log lines without a pause.
//!
//! The first lines are written before the timer starts. Each line lets the next
//! thread run, so the order is always the same, and `cargo xtask test` compares it.
//! Then the timer runs. Every line takes a while to write, so ticks are often due in
//! the middle of one. No other line may start there, and every thread must make
//! progress. Logs each check. If one fails, the kernel ends QEMU.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::fmt;
use core::hint;
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use ferux_core::cpu::{self, gdt, idt};
use ferux_core::qemu::{self, Outcome};
use ferux_core::{frames, paging, thread, timer};
use kernel::{error, info, log};

ferux_core::entry_point!(main);

/// How many threads write lines.
const THREADS: u64 = 3;

/// How many lines each thread writes without the timer. The test case in `xtask` has
/// all of them.
const FIRST_LINES: u64 = 3;

/// How many lines each thread writes with the timer.
const LINES: u64 = 20;

/// The length of a pause in the middle of a line, in loops of a few instructions.
const PAUSE_LOOPS: u32 = 1_000;

/// How many lines were started without the timer.
static STARTED: AtomicU64 = AtomicU64::new(0);

/// How many lines each thread has written with the timer.
static WRITTEN: [AtomicU64; THREADS as usize] = [const { AtomicU64::new(0) }; THREADS as usize];

/// Whether a [`SlowText`] is being written now.
static WRITING: AtomicBool = AtomicBool::new(false);

/// How many threads have ended.
static ENDED: AtomicU64 = AtomicU64::new(0);

/// A text that takes a while to write. It ends the test if another one is being
/// written at the same time.
struct SlowText;

impl fmt::Display for SlowText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let alone = !WRITING.swap(true, Ordering::Relaxed);
        for part in ["this ", "line ", "is ", "whole"] {
            for _ in 0..PAUSE_LOOPS {
                hint::spin_loop();
            }
            f.write_str(part)?;
        }
        WRITING.store(false, Ordering::Relaxed);
        // The log is locked here, so this cannot write a line. A panic report can.
        assert!(alone, "two lines were written at the same time");
        assert!(!cpu::interrupts_enabled(), "a line can be interrupted");
        Ok(())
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

    for thread in 0..THREADS {
        thread::spawn("first lines", move || write_first_lines(thread))
            .expect("there is enough memory");
    }
    while ENDED.load(Ordering::Relaxed) < THREADS {
        thread::yield_now();
    }
    check("each line lets the next thread run", true);

    timer::init(None).expect("the timer is started only once, here");
    for thread in 0..THREADS as usize {
        thread::spawn("lines", move || write_lines(thread)).expect("there is enough memory");
    }
    // This thread does not yield, so the others continue only if the timer pauses it.
    while ENDED.load(Ordering::Relaxed) < 2 * THREADS {
        hint::spin_loop();
    }
    info!("all checks passed");
    cpu::idle_forever()
}

/// Writes lines while no tick arrives.
fn write_first_lines(thread: u64) {
    for line in 0..FIRST_LINES {
        // The threads start in the order of their numbers.
        if STARTED.fetch_add(1, Ordering::Relaxed) != line * THREADS + thread {
            check("each line lets the next thread run", false);
        }
        info!("thread {thread}, line {line}");
    }
    ENDED.fetch_add(1, Ordering::Relaxed);
}

/// Writes lines while the timer runs.
fn write_lines(thread: usize) {
    for line in 0..LINES {
        info!("thread {thread}, slow line {line}: {SlowText}");
        WRITTEN[thread].fetch_add(1, Ordering::Relaxed);
    }
    let progress = WRITTEN
        .iter()
        .all(|lines| lines.load(Ordering::Relaxed) > 0);
    check("every thread makes progress", progress);
    ENDED.fetch_add(1, Ordering::Relaxed);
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
