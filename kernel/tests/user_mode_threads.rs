//! Test kernel: many threads run programs that end, while the timer switches between
//! them at any moment.
//!
//! First, several threads cause page faults again and again, each at addresses of its
//! own. Each run must end with the right address and registers, also if other threads
//! have run right before or after the exception. Then many threads start, run a
//! program and end, and no memory is lost. Logs each check, then reports the result to
//! QEMU.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::panic::PanicInfo;

use ferux_core::cpu::idt::Registers;
use ferux_core::cpu::trigger::PATTERNS;
use ferux_core::cpu::user_mode::{self, Exception, Exit, UserContext};
use ferux_core::cpu::{self, gdt, idt};
use ferux_core::paging::user_space::{self, Access, UserSpace};
use ferux_core::qemu::{self, Outcome};
use ferux_core::thread::{self, JoinHandle};
use ferux_core::{frames, paging, timer};
use kernel::{error, info, log};

ferux_core::entry_point!(main);

const CODE: u64 = 0x40_0000;
const DATA: u64 = 0x50_0000;

/// Nothing is mapped here. Each thread uses the addresses from its own multiple on.
const MISSING: u64 = 0x1000_0000;

/// How many threads cause page faults, and for how many ticks of the timer.
const FAULTING: u64 = 4;
const TICKS: u64 = 300;

/// The number of threads that start together, and how often that happens.
const GROUP: usize = 5;
const GROUPS: usize = 40;

/// How many ticks the memory of the threads may take to come back.
const LIMIT: u64 = 500;

const BREAKPOINT: u8 = 3;
const PAGE_FAULT: u8 = 14;

fn main() -> ! {
    log::init();
    gdt::init().expect("the GDT is loaded only once, here");
    idt::init(log::report_breakpoint).expect("the IDT is loaded only once, here");
    frames::init().expect("the memory map has usable memory");
    paging::init().expect("the page tables are switched only once, here");
    timer::init(None).expect("the timer is started only once, here");
    cpu::enable_interrupts().expect("the IDT is loaded and no lock is held");
    thread::init().expect("threads are started only once, here");

    check_faults();
    check_memory();
    qemu::exit(Outcome::Success)
}

/// Several threads cause page faults, and each one gets its own address.
fn check_faults() {
    let end = timer::ticks() + TICKS;
    let start = |number: u64| {
        thread::spawn("faulting", move || cause_faults(number, end))
            .expect("there is enough memory")
    };
    let handles: [JoinHandle<u64>; FAULTING as usize] =
        core::array::from_fn(|index| start(index as u64 + 1));
    let runs: [u64; FAULTING as usize] = handles.map(JoinHandle::join);
    info!("runs of each thread: {runs:?}");
    check(
        "every page fault has its own address",
        runs.iter().all(|&runs| runs > 0),
    );
}

/// Lets a program loop for a moment and then write to a missing page, until the timer
/// has counted to `end`. Returns how often it did.
fn cause_faults(number: u64, end: u64) -> u64 {
    let mut space = program(&[
        0x48, 0xff, 0xc9, // dec rcx
        0x75, 0xfb, // jnz to the start
        0x48, 0xff, 0xc0, // inc rax
        0x88, 0x03, // mov [rbx], al
    ]);
    let mut runs = 0;
    while timer::ticks() < end {
        let address = MISSING * number + runs % 1000;
        let registers = Registers {
            rax: number << 32 | runs,
            rbx: address,
            rcx: runs % 100 + 1,
            ..PATTERNS
        };
        let mut context = UserContext::new(CODE, 0);
        context.registers = registers;
        let exit = user_mode::run(&mut context, &mut space);
        let expected = Exit::Exception(Exception {
            vector: PAGE_FAULT,
            // A write from user mode to a page that is not mapped.
            error_code: Some(0x6),
            address: Some(address),
        });
        let right = exit == expected
            && context.registers
                == Registers {
                    rax: registers.rax + 1,
                    rcx: 0,
                    ..registers
                }
            && context.rip == CODE + 8
            && user_space::kernel_tables_in_use();
        if !right {
            error!("run {runs} of thread {number}: {exit:x?}, {context:x?}");
            check("a page fault has its own address and registers", false);
        }
        runs += 1;
    }
    runs
}

/// Threads that run a program and end give all of their memory back.
fn check_memory() {
    // The first threads can need page tables for the stacks and the heap.
    start_group(0);
    let mut free = 0;
    let settled = soon(|| {
        // The idle thread frees the memory of threads that have ended.
        let before = core::mem::replace(&mut free, frames::counts().free);
        before == free
    });
    check("the first threads have ended", settled);
    for group in 1..=GROUPS {
        start_group(group as u64);
    }
    check("no frame is lost", soon(|| frames::counts().free == free));
}

/// Starts [`GROUP`] threads, and waits until all of them have ended.
fn start_group(group: u64) {
    let handles: [JoinHandle<bool>; GROUP] = core::array::from_fn(|index| {
        let start = group << 32 | (index as u64) << 24;
        thread::spawn("short", move || count(start)).expect("there is enough memory")
    });
    if !handles.map(JoinHandle::join).iter().all(|&right| right) {
        check("a program of a short thread counts", false);
    }
}

/// Runs a new program some times. It adds 1 to a register and to its data each time.
fn count(start: u64) -> bool {
    let mut space = program(&[
        0x48, 0xff, 0xc0, // inc rax
        0x48, 0xff, 0x03, // inc qword ptr [rbx]
        0xcc, // int3
        0xeb, 0xf7, // jmp to the start
    ]);
    let mut context = UserContext::new(CODE, 0);
    context.registers.rax = start;
    context.registers.rbx = DATA;
    let breakpoint = Exit::Exception(Exception {
        vector: BREAKPOINT,
        error_code: None,
        address: None,
    });
    (1..=20).all(|run| {
        user_mode::run(&mut context, &mut space) == breakpoint
            && context.registers.rax == start + run
            && space.read_u64(DATA) == Ok(run)
    })
}

/// An address space with this code and one page for data.
fn program(code: &[u8]) -> UserSpace {
    let mut space = UserSpace::new().expect("there is enough memory");
    for (address, access) in [(CODE, Access::Executable), (DATA, Access::Writable)] {
        space
            .map(address, 1, access)
            .expect("the page is free, and there is enough memory");
    }
    space.fill(CODE, code).expect("the program has a code page");
    space
}

/// Lets other threads run until `check` is true. Returns whether that happened within
/// [`LIMIT`].
fn soon(mut check: impl FnMut() -> bool) -> bool {
    let end = timer::ticks() + LIMIT;
    loop {
        if check() {
            return true;
        }
        if timer::ticks() >= end {
            return false;
        }
        thread::sleep(core::time::Duration::from_millis(20));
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
