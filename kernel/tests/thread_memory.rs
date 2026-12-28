//! Test kernel: the memory of threads.
//!
//! Lets the start of a thread fail at every step for which memory can run out, and
//! checks that everything is given back. Then starts and ends 1,000 threads in
//! groups, and checks that no memory is lost and that no two threads share a stack.
//! This kernel does not start the timer, so the order is the same in every run.
//! Logs each check, then reports the result to QEMU.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::boxed::Box;
use core::hint::black_box;
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use ferux_core::cpu::{self, gdt, idt};
use ferux_core::frames::{self, FRAME_SIZE, Frames};
use ferux_core::qemu::{self, Outcome};
use ferux_core::sync::SpinLock;
use ferux_core::thread::{self, SpawnError};
use ferux_core::{heap, paging};
use kernel::{error, info, log};

ferux_core::entry_point!(main);

/// How many threads start with almost no memory. The table of threads has to grow
/// for two of them.
const LARGE: usize = 8;

/// The size of the heap block that the record of a thread gets.
const RECORD_BLOCK: usize = 128;

/// How many of these blocks fit in a frame.
const BLOCKS: usize = FRAME_SIZE / RECORD_BLOCK;

/// The number of threads in a group, and the number of groups.
const GROUP: usize = 20;
const GROUPS: usize = 50;

/// The number of frames in the stack of a thread.
const STACK_FRAMES: usize = 64 * 1024 / FRAME_SIZE;

/// Room for every frame of the 256 MiB that QEMU gives the machine.
const MAX_FRAMES: usize = 256 * 1024 * 1024 / FRAME_SIZE;

/// The frames that are taken away, so that only a few are free.
static HELD: SpinLock<[Option<Frames<'static>>; MAX_FRAMES]> =
    SpinLock::new([const { None }; MAX_FRAMES]);

/// How many [`Value`]s were dropped.
static DROPPED: AtomicUsize = AtomicUsize::new(0);

/// How many threads of the groups have ended.
static ENDED: AtomicUsize = AtomicUsize::new(0);

/// Whether the threads of [`check_failures`] may end.
static STOP: AtomicBool = AtomicBool::new(false);

/// A value that counts when it is dropped. It is so large that a closure with it
/// needs a frame of its own on the heap.
struct Value([u8; 3000]);

impl Value {
    fn new() -> Self {
        Self([7; 3000])
    }

    fn is_unchanged(&self) -> bool {
        self.0 == [7; 3000]
    }
}

impl Drop for Value {
    fn drop(&mut self) {
        DROPPED.fetch_add(1, Ordering::Relaxed);
    }
}

fn main() -> ! {
    log::init();
    gdt::init().expect("the GDT is loaded only once, here");
    idt::init(log::report_breakpoint).expect("the IDT is loaded only once, here");
    frames::init().expect("the memory map has usable memory");
    paging::init().expect("the page tables are switched only once, here");
    // No device interrupt arrives, because all of them are masked.
    cpu::enable_interrupts().expect("the IDT is loaded and no lock is held");
    thread::init().expect("threads are started only once, here");

    check_failures();
    check_groups();
    qemu::exit(Outcome::Success)
}

/// Starts threads while almost no memory is free, with one more free frame each
/// time, until it works.
fn check_failures() {
    // The page tables for the stacks exist after this.
    thread::spawn("first", wait_for_stop).expect("there is enough memory");
    // The first record below needs a new frame, so its request can fail too.
    let blocks = use_up_blocks();

    let mut failures = 0;
    let mut dropped = 0;
    for _ in 0..LARGE {
        let mut held = HELD.lock();
        for slot in held.iter_mut().filter(|slot| slot.is_none()) {
            let Ok(frame) = frames::allocate() else {
                break;
            };
            *slot = Some(frame);
        }
        check("no memory is free", frames::counts().free == 0);
        let mut slots = held.iter_mut().filter(|slot| slot.is_some());
        loop {
            let before = memory();
            let value = Value::new();
            let result = thread::spawn("large", move || {
                wait_for_stop();
                check("the value is not changed", value.is_unchanged());
            });
            if result.is_ok() {
                break;
            }
            failures += 1;
            dropped += 1;
            let undone = result.err() == Some(SpawnError::OutOfMemory)
                && memory() == before
                && DROPPED.load(Ordering::Relaxed) == dropped;
            if !undone {
                check("a failed start gives everything back", false);
            }
            // One frame more for the next try.
            *slots.next().expect("there is memory to give back") = None;
        }
    }
    info!("{failures} failed starts, {LARGE} threads");
    drop(blocks);
    // Each thread needs a frame for its closure and those of its stack. One needs
    // a frame for the block of its record, and two need one for a larger table.
    check(
        "a start fails until there is memory for every step",
        failures >= (1 + STACK_FRAMES) * LARGE + 3,
    );
    HELD.lock().fill_with(|| None);

    STOP.store(true, Ordering::Relaxed);
    thread::yield_now();
    check(
        "every value was dropped once",
        DROPPED.load(Ordering::Relaxed) == dropped + LARGE,
    );
}

/// Takes all free blocks of the size of a record from the heap, so that the next
/// request for one needs a new frame.
fn use_up_blocks() -> [Option<Box<[u8; RECORD_BLOCK]>>; 2 * BLOCKS] {
    let mut blocks = [const { None }; 2 * BLOCKS];
    let mut slots = blocks.iter_mut();
    let taken = heap::usage().taken;
    while heap::usage().taken == taken {
        let slot = slots.next().expect("less than one frame of blocks is free");
        *slot = Some(Box::new([0; RECORD_BLOCK]));
    }
    // The heap has just taken a new frame, and one block of it is in use.
    for slot in slots.take(BLOCKS - 1) {
        *slot = Some(Box::new([0; RECORD_BLOCK]));
    }
    // Keeps the compiler from leaving out the requests.
    black_box(&blocks);
    blocks
}

/// Lets the other threads run until [`STOP`] is set.
fn wait_for_stop() {
    while !STOP.load(Ordering::Relaxed) {
        thread::yield_now();
    }
}

/// The free frames and the memory that the heap took from them, in frames, and the
/// bytes of the heap that are in use. The heap keeps the frames that it takes for
/// small requests, so only the sum stays the same.
fn memory() -> (usize, usize) {
    let heap = heap::usage();
    (frames::counts().free + heap.taken / FRAME_SIZE, heap.used)
}

/// Starts and ends the same number of threads again and again.
fn check_groups() {
    run_group(0);
    let first = frames::counts();
    for group in 1..GROUPS {
        run_group(group);
    }
    info!("{} threads, {:?}", GROUP * GROUPS, frames::counts());
    check(
        "the last group leaves as much memory free as the first one",
        frames::counts() == first,
    );
    thread::spawn("last", || {}).expect("there is enough memory");
    check(
        "the next start frees all threads that have ended",
        frames::counts().free == first.free + (GROUP - 1) * STACK_FRAMES,
    );
    thread::yield_now();
}

/// Starts a group of threads, and waits until all of them have ended.
fn run_group(group: usize) {
    for index in 0..GROUP {
        let result = thread::spawn("group", move || {
            // Different for each thread that exists at the same time. It fills a
            // part of the stack, so another thread on the same stack changes it.
            let values = black_box([group * GROUP + index; 512]);
            for _ in 0..3 {
                thread::yield_now();
            }
            if *black_box(&values) != [group * GROUP + index; 512] {
                check("a thread has its own stack", false);
            }
            ENDED.fetch_add(1, Ordering::Relaxed);
        });
        if result.is_err() {
            check("there is enough memory for a group", false);
        }
    }
    while ENDED.load(Ordering::Relaxed) < (group + 1) * GROUP {
        thread::yield_now();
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
