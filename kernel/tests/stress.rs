//! Test kernel: many threads do mixed work at the same time.
//!
//! In each round, some threads ("worker") do a fixed number of steps. A step uses
//! memory, starts another thread and waits for its end, sleeps, sends an item through
//! wait queues, or changes a shared value behind a spin lock or a mutex. Which steps a
//! worker does comes from a random number generator with a fixed start value, so every
//! run does the same work. The order of the threads still depends on the timer.
//!
//! After each round, all sums must be right and all memory must be free again. A worker
//! that stops making progress ends the test with a message. The measurements in the log
//! do not decide whether the test passes.
//!
//! To run it for longer, raise [`ROUNDS`], and the time limit of the test runner in
//! `xtask/src/test.rs`.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;
use core::hint::black_box;
use core::ops::Range;
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use core::time::Duration;

use ferux_core::cpu::{self, gdt, idt};
use ferux_core::frames::{self, FRAME_SIZE};
use ferux_core::qemu::{self, Outcome};
use ferux_core::sync::{Mutex, SpinLock};
use ferux_core::thread::{self, JoinHandle, WaitQueue};
use ferux_core::{heap, measure, paging, timer};
use kernel::{error, info, log};

ferux_core::entry_point!(main);

/// The start value of the random numbers. Another value gives other work.
const SEED: u64 = 0x5eed_0f0f_2026_0400;

/// How often everything is done.
const ROUNDS: u64 = 5;

/// How many workers a round has, and how many steps each of them does.
const WORKERS: usize = 8;
const STEPS: u64 = 200;

/// How many threads receive the items that the workers send.
const RECEIVERS: usize = 2;

/// The workers and the receivers.
const THREADS: usize = WORKERS + RECEIVERS;

/// More threads than a round ever has at the same time, with those that have ended but
/// are not freed yet: each worker has at most one of them and one that runs.
const CROWD: u64 = 64;
const _: () = assert!(CROWD as usize > THREADS + 2 * WORKERS);

/// How many ticks a thread may go without progress. This is much longer than a step
/// takes, also on a busy computer.
const LIMIT: u64 = 1_000;

/// How many frames the stack of a thread has.
const STACK_FRAMES: usize = 64 * 1024 / FRAME_SIZE;

/// How many steps each thread of the round has done, or [`ENDED`].
static PROGRESS: [AtomicU64; THREADS] = [const { AtomicU64::new(0) }; THREADS];
const ENDED: u64 = u64::MAX;

/// Woken on every tick.
static ALARM: WaitQueue = WaitQueue::new();

/// The items on their way from the workers to the receivers, and the threads that wait
/// for room or for an item.
static ITEMS: SpinLock<Buffer> = SpinLock::new(Buffer {
    items: [Item {
        number: 0,
        receipt_for: None,
    }; 4],
    count: 0,
    senders: 0,
});
static ROOM: WaitQueue = WaitQueue::new();
static ITEM: WaitQueue = WaitQueue::new();

/// For each worker, whether an item that it sent has arrived.
static RECEIPTS: [Receipt; WORKERS] = [const { Receipt::new() }; WORKERS];

/// Two numbers whose sum is always 0, except while the lock is held.
static PAIR: SpinLock<(i64, i64)> = SpinLock::new((0, 0));

/// A sum that threads change while others run.
static SLOW_SUM: Mutex<u64> = Mutex::new(0);

/// A number for a receiver.
#[derive(Clone, Copy)]
struct Item {
    number: u64,
    /// The worker that waits until the item has arrived, if there is one.
    receipt_for: Option<usize>,
}

/// Tells one worker that its item has arrived. Nobody else waits in this queue, and it is
/// woken only once for each item. So a wakeup that gets lost here is noticed. In the
/// queues above, the next wakeup can make up for it.
struct Receipt {
    given: AtomicBool,
    queue: WaitQueue,
}

impl Receipt {
    const fn new() -> Self {
        Self {
            given: AtomicBool::new(false),
            queue: WaitQueue::new(),
        }
    }

    fn give(&self) {
        self.given.store(true, Ordering::Relaxed);
        self.queue.wake_one();
    }

    fn wait(&self) {
        self.queue
            .wait_until(|| self.given.swap(false, Ordering::Relaxed).then_some(()));
    }
}

/// Up to four items, and how many workers can still send one.
struct Buffer {
    items: [Item; 4],
    count: usize,
    senders: usize,
}

/// What the threads of a round did. The workers count what they have done, and the
/// other side must come to the same result.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Sums {
    /// How many items were sent or received, and their sum.
    items: u64,
    item_sum: u64,
    /// What was added to [`PAIR`].
    pair: i64,
    /// What was added to [`SLOW_SUM`].
    slow: u64,
}

impl Sums {
    fn add(&mut self, other: Self) {
        self.items += other.items;
        self.item_sum += other.item_sum;
        self.pair += other.pair;
        self.slow += other.slow;
    }
}

/// Random numbers that are the same in every run (the generator "xorshift64*").
struct Random(u64);

impl Random {
    fn new(round: u64, worker: usize) -> Self {
        // A different start value for each worker in each round, and never 0.
        let mut random = Self((SEED ^ (round << 32 | worker as u64)) | 1 << 63);
        random.below(2);
        random
    }

    /// Returns a number from 0 to `end - 1`.
    fn below(&mut self, end: u64) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 32) % end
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

    info!("Start value of the random numbers: {SEED:#x}");
    info!("{ROUNDS} rounds, {WORKERS} workers with {STEPS} steps each");
    let mut started = crowd();
    let mut first = None;
    for round in 1..=ROUNDS {
        started += run_round(round);
        check("the memory of all threads is freed", all_freed(started));
        let (free, used) = memory();
        info!("Round {round}: {started} threads so far, {free} frames free, {used} bytes used");
        let (first_free, first_used) = *first.get_or_insert((free, used));
        check(
            "the heap uses as much as after the first round",
            used == first_used,
        );
        // Tables for new pages may stay, but that is less than one stack.
        check("no stack is lost", free + STACK_FRAMES > first_free);
    }

    for entry in measure::stack_use() {
        let (thread, bytes, threads) = (entry.thread, entry.bytes, entry.threads);
        info!("Stack: {bytes} bytes in thread {thread}, the most of {threads}");
    }
    if let Some(switches) = measure::take_switches() {
        info!("Context switch: {switches}");
    }
    qemu::exit(Outcome::Success)
}

/// Starts more threads than a round has at any time, and lets all of them exist at once.
/// So the table of threads never has to grow later, and the heap uses the same amount
/// of memory after every round. Returns how many threads it started.
fn crowd() -> u64 {
    static OPEN: AtomicBool = AtomicBool::new(false);
    for _ in 0..CROWD {
        let wait = || ALARM.wait_until(|| OPEN.load(Ordering::Relaxed).then_some(()));
        start("crowd", wait);
    }
    OPEN.store(true, Ordering::Relaxed);
    check("the first threads are freed", all_freed(CROWD));
    CROWD
}

/// Runs all threads of a round until they have ended, and compares their sums. Returns
/// how many threads were started.
fn run_round(round: u64) -> u64 {
    for progress in &PROGRESS {
        progress.store(0, Ordering::Relaxed);
    }
    measure::take_interrupts_off();
    ITEMS.lock().senders = WORKERS;
    *PAIR.lock() = (0, 0);
    *SLOW_SUM.lock() = 0;

    let workers: Vec<_> = (0..WORKERS)
        .map(|index| start("worker", move || work(round, index)))
        .collect();
    let receivers: Vec<_> = (WORKERS..THREADS)
        .map(|index| start("receiver", move || receive(index)))
        .collect();
    watch(0..WORKERS);
    watch(WORKERS..THREADS);

    let mut expected = Sums::default();
    let mut threads = THREADS as u64;
    for (sums, children) in workers.into_iter().map(JoinHandle::join) {
        expected.add(sums);
        threads += children;
    }
    // Statements of their own, so the spin lock is free before the mutex is locked.
    let pair = PAIR.lock().0;
    let slow = *SLOW_SUM.lock();
    let mut sums = Sums {
        pair,
        slow,
        ..Sums::default()
    };
    for received in receivers.into_iter().map(JoinHandle::join) {
        sums.add(received);
    }
    // The log keeps interrupts off for long, so this is measured without its lines.
    if let Some(times) = measure::take_interrupts_off() {
        info!("Round {round}: interrupts off {times}");
    }
    if sums != expected {
        info!("{sums:?} instead of {expected:?}");
    }
    check("every sum is right", sums == expected);
    threads
}

/// Waits until some threads of the round have ended. Ends the test if one of them makes
/// no progress for [`LIMIT`] ticks.
fn watch(threads: Range<usize>) {
    let mut last = [(0, timer::ticks()); THREADS];
    let stuck = ALARM.wait_until(|| {
        let now = timer::ticks();
        let mut all_ended = true;
        for index in threads.clone() {
            let steps = PROGRESS[index].load(Ordering::Relaxed);
            if steps != last[index].0 {
                last[index] = (steps, now);
            }
            all_ended &= steps == ENDED;
            if steps != ENDED && now - last[index].1 > LIMIT {
                return Some(Some((index, steps)));
            }
        }
        all_ended.then_some(None)
    });
    if let Some((index, steps)) = stuck {
        error!("thread {index} of the round makes no progress after {steps} steps");
        qemu::exit(Outcome::Failure);
    }
}

/// The closure of a worker. Returns what it has done, and how many threads it started.
fn work(round: u64, index: usize) -> (Sums, u64) {
    let mut random = Random::new(round, index);
    let mut sums = Sums::default();
    let mut children = 0;
    // Blocks that live longer than a step.
    let mut blocks: [Option<Block>; 4] = [const { None }; 4];
    for step in 1..=STEPS {
        match random.below(16) {
            0..4 => {
                let slot = random.below(4) as usize;
                let size = 1 + random.below(6_000) as usize;
                // This also checks and frees the old block.
                blocks[slot] = Some(Block::new(size, random.below(256) as u8));
            }
            4..6 => {
                children += 1;
                run_child(&mut random);
            }
            6 => sleep(&mut random),
            7..10 => {
                let number = random.below(1_000);
                // Without a receipt, the worker goes on at once, so the buffer gets full.
                let receipt_for = (random.below(2) == 0).then_some(index);
                let item = Item {
                    number,
                    receipt_for,
                };
                ROOM.wait_until(|| ITEMS.lock().push(item));
                ITEM.wake_one();
                if receipt_for.is_some() {
                    RECEIPTS[index].wait();
                }
                sums.items += 1;
                sums.item_sum += number;
            }
            10..13 => {
                let number = random.below(1_000) as i64;
                let mut pair = PAIR.lock();
                pair.0 += number;
                let is_right = pair.0 + pair.1 == number;
                pair.1 -= number;
                drop(pair);
                require("only one thread has the spin lock", is_right);
                sums.pair += number;
            }
            13..15 => {
                let number = random.below(1_000);
                add_slowly(number);
                sums.slow += number;
            }
            _ => thread::yield_now(),
        }
        require("interrupts are on after a step", cpu::may_wait());
        PROGRESS[index].store(step, Ordering::Relaxed);
    }
    drop(blocks);
    // The receivers may have to end now.
    ITEMS.lock().senders -= 1;
    ITEM.wake_all();
    PROGRESS[index].store(ENDED, Ordering::Relaxed);
    (sums, children)
}

/// Starts a thread that uses its stack and the heap, and compares its result.
fn run_child(random: &mut Random) {
    let numbers = [(); 32].map(|()| random.below(1_000));
    let boxed = Box::new(numbers);
    let yields = random.below(3);
    let child = start("child", move || {
        // A copy on the stack, which must not change while other threads run.
        let copy = black_box(*boxed);
        for _ in 0..yields {
            thread::yield_now();
        }
        black_box(&copy).iter().sum::<u64>()
    });
    require(
        "a thread returns its sum",
        child.join() == numbers.iter().sum(),
    );
}

/// The closure of a receiver: takes items until no worker can send one.
fn receive(index: usize) -> Sums {
    let mut sums = Sums::default();
    while let Some(item) = ITEM.wait_until(|| ITEMS.lock().pop()) {
        ROOM.wake_one();
        if let Some(worker) = item.receipt_for {
            RECEIPTS[worker].give();
        }
        sums.items += 1;
        sums.item_sum += item.number;
        PROGRESS[index].store(sums.items, Ordering::Relaxed);
    }
    PROGRESS[index].store(ENDED, Ordering::Relaxed);
    sums
}

/// Sleeps for a random time of up to three ticks.
fn sleep(random: &mut Random) {
    let time = Duration::from_micros(random.below(30_000));
    let start = timer::uptime();
    thread::sleep(time);
    require("a sleep is long enough", timer::uptime() - start >= time);
}

/// Adds `number` to the value behind the mutex, and lets other threads run while it has
/// the mutex.
fn add_slowly(number: u64) {
    // Both ways to get the mutex.
    let mut sum = SLOW_SUM.try_lock().unwrap_or_else(|| SLOW_SUM.lock());
    // A change by another thread between the two lines would be lost.
    let old = *sum;
    thread::yield_now();
    *sum = old + number;
}

/// A block on the heap in which every byte has the same value.
struct Block {
    bytes: Vec<u8>,
    value: u8,
}

impl Block {
    fn new(size: usize, value: u8) -> Self {
        let bytes = vec![value; size];
        Self { bytes, value }
    }
}

impl Drop for Block {
    fn drop(&mut self) {
        // Compares each byte with the one after it, which is fast.
        let bytes = &self.bytes;
        let is_same = bytes[0] == self.value && bytes[1..] == bytes[..bytes.len() - 1];
        require("nothing else changes a block on the heap", is_same);
    }
}

impl Buffer {
    /// Adds an item. Returns `None` if there is no room.
    fn push(&mut self, item: Item) -> Option<()> {
        *self.items.get_mut(self.count)? = item;
        self.count += 1;
        Some(())
    }

    /// Takes the oldest item. Returns `None` if there is none now, and `Some(None)` if
    /// there will never be one again.
    fn pop(&mut self) -> Option<Option<Item>> {
        if self.count == 0 {
            return (self.senders == 0).then_some(None);
        }
        self.count -= 1;
        let item = self.items[0];
        self.items.rotate_left(1);
        Some(Some(item))
    }
}

fn start<T: Send + 'static>(
    name: &str,
    main: impl FnOnce() -> T + Send + 'static,
) -> JoinHandle<T> {
    thread::spawn(name, main).expect("there is enough memory")
}

/// Waits until the memory of `started` threads is free again. Returns whether that
/// happened within [`LIMIT`].
fn all_freed(started: u64) -> bool {
    let end = timer::ticks() + LIMIT;
    ALARM.wait_until(|| {
        let freed: u64 = measure::stack_use().map(|entry| entry.threads).sum();
        (freed == started || timer::ticks() >= end).then_some(freed == started)
    })
}

/// How many frames are free, and how many bytes of the heap are in use. Frames that the
/// heap keeps for later count as free.
fn memory() -> (usize, usize) {
    let heap = heap::usage();
    (frames::counts().free + heap.taken / FRAME_SIZE, heap.used)
}

/// Ends the test if `ok` is false. Unlike [`check`], it logs nothing otherwise.
fn require(name: &str, ok: bool) {
    if !ok {
        check(name, ok);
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
