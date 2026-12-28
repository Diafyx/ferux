//! Test kernel: the context switch, on two stacks.
//!
//! Switches 10,000 times to a second stack and back, and checks that every register
//! that a function must keep has its value after each switch. Checks the alignment
//! of the new stack, its guard pages, and that its memory comes back. Then runs
//! code on a second stack that pauses and continues, and checks on both sides that
//! interrupts are on or off as they were before. Logs each check, then reports the
//! result to QEMU.
//!
//! The last check must panic: a handler must not switch to another stack.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::panic::PanicInfo;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use ferux_core::cpu::idt::Frame;
use ferux_core::cpu::{self, gdt, idt, trigger};
use ferux_core::paging::pages::{self, Error, Guards};
use ferux_core::paging::{self, PAGE_SIZE};
use ferux_core::qemu::{self, Outcome};
use ferux_core::sync::SpinLock;
use ferux_core::thread::switch_test;
use ferux_core::{frames, timer};
use kernel::{error, info, log};

ferux_core::entry_point!(main);

/// How often [`switch_test::check_registers`] switches to the other stack and back.
const ROUNDS: u64 = 10_000;

/// A lock that the code on the second stack takes.
static LOCK: SpinLock<()> = SpinLock::new(());

/// The address of a local variable of [`second`].
static LOCAL_ADDRESS: AtomicU64 = AtomicU64::new(0);

/// Set when every other check has passed.
static LAST_CHECK: AtomicBool = AtomicBool::new(false);

fn on_breakpoint(_frame: &Frame) {
    if LAST_CHECK.load(Ordering::Relaxed) {
        switch_test::switch();
    }
}

fn main() -> ! {
    log::init();
    gdt::init().expect("the GDT is loaded only once, here");
    idt::init(on_breakpoint).expect("the IDT is loaded only once, here");
    frames::init().expect("the memory map has usable memory");
    let early = switch_test::start(|| {});
    check(
        "there is no stack before the switch of the page tables",
        early == Err(Error::OutOfAddresses),
    );
    paging::init().expect("the page tables are switched only once, here");
    timer::init(None).expect("the timer is started only once, here");
    cpu::enable_interrupts().expect("the IDT is loaded and no lock is held");

    let registers = switch_test::check_registers(ROUNDS).expect("there is enough memory");
    for (number, name) in switch_test::SAVED_REGISTERS.iter().enumerate() {
        if registers.changed & (1 << number) != 0 {
            error!("{name} has another value after a switch");
        }
    }
    check(
        "every register keeps its value on both stacks",
        registers.changed == 0,
    );
    info!(
        "stack pointer at the start: {:#x}",
        registers.entry_stack_pointer
    );
    check(
        "a new stack is aligned for the calling convention",
        (registers.entry_stack_pointer + 8).is_multiple_of(16),
    );
    check("interrupts are on after the switches", cpu::may_wait());

    // The page tables for the second stack exist now.
    let before = frames::counts();
    let below = pages::allocate(1, Guards::None).expect("there is enough memory");
    // Interrupts are off here and on there at the first switches, and the other
    // way round at the last ones. So a side that does not get its own state back
    // shows up.
    cpu::disable_interrupts();
    let stack = switch_test::start(second).expect("there is enough memory");
    check(
        "interrupts stay off on the first stack",
        !cpu::interrupts_enabled(),
    );
    switch_test::switch();
    cpu::enable_interrupts().expect("no lock is held after a switch");
    switch_test::switch();
    check("interrupts are on on the first stack", cpu::may_wait());
    check("ticks arrive on the first stack", timer::wait_for_tick());

    info!("second stack: {stack:#x?}");
    let local = LOCAL_ADDRESS.load(Ordering::Relaxed);
    check(
        "the second function ran on the second stack",
        stack.contains(&local),
    );
    let above = pages::allocate(1, Guards::None).expect("there is enough memory");
    check(
        "the stack has a guard page on each side",
        paging::lookup(stack.start - PAGE_SIZE) == Ok(None)
            && paging::lookup(stack.end) == Ok(None)
            && above.address() == stack.end + PAGE_SIZE,
    );
    switch_test::switch();
    check("interrupts are on after the end", cpu::may_wait());
    switch_test::free();
    drop((below, above));
    check(
        "the memory of the stack is free again",
        frames::counts() == before,
    );

    // The first request fails, but its page tables stay for the second one, which
    // leaves one frame.
    let all = pages::allocate(before.free, Guards::None).map(|_| ());
    let left = frames::counts().free;
    let most = pages::allocate(left - 1, Guards::None);
    check(
        "almost all memory is in use",
        all == Err(Error::OutOfFrames) && most.is_ok(),
    );
    check(
        "a stack without memory is an error",
        switch_test::start(|| {}) == Err(Error::OutOfFrames),
    );
    drop(most);
    check(
        "a stack can be used again after that",
        switch_test::start(|| {}).is_ok(),
    );

    LAST_CHECK.store(true, Ordering::Relaxed);
    trigger::breakpoint();
    error!("failed: a handler switched to another stack");
    qemu::exit(Outcome::Failure)
}

/// Runs on the second stack. Each switch here continues `main`, and each one there
/// continues this function.
fn second() {
    let local = 0u8;
    LOCAL_ADDRESS.store(ptr::from_ref(&local).addr() as u64, Ordering::Relaxed);
    // They were off in the code that switched here.
    check("interrupts are on on a new stack", cpu::may_wait());
    drop(LOCK.lock());
    check(
        "interrupts are on after a lock",
        cpu::may_wait() && cpu::enable_interrupts() == Ok(()),
    );
    check("ticks arrive on the second stack", timer::wait_for_tick());
    check("a breakpoint returns", trigger::breakpoint());

    // Interrupts are off in `main` before and after this switch.
    switch_test::switch();
    check("interrupts are on after a switch", cpu::may_wait());

    cpu::disable_interrupts();
    switch_test::switch();
    // They are on in `main` now.
    check(
        "interrupts stay off on the second stack",
        !cpu::interrupts_enabled(),
    );
    switch_test::switch();
    cpu::enable_interrupts().expect("no lock is held after a switch");
}

/// Logs the result of a check. If it failed, ends the test.
fn check(name: &str, ok: bool) {
    if !ok {
        error!("failed: {name}");
        qemu::exit(Outcome::Failure);
    }
    info!("ok: {name}");
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, |token, info| {
        log::report_panic(token, info);
        let expected = info.message().as_str() == Some("a thread switch inside a handler");
        qemu::exit(if expected && LAST_CHECK.load(Ordering::Relaxed) {
            Outcome::Success
        } else {
            Outcome::Failure
        })
    })
}
