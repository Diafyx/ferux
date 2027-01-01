//! Test kernel: programs make system calls with `int 0x80`.
//!
//! The programs are a few instructions of machine code. They show that the kernel gets
//! the registers of a call, that the answer changes only four registers, that the program
//! goes on afterwards or ends with its exit code, and that no other vector is open.
//! Several threads make calls at the same time. Logs each check, then reports the result
//! to QEMU.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::panic::PanicInfo;
use core::sync::atomic::{AtomicU32, Ordering};
use core::time::Duration;

use ferux_abi::{Call, Error, VECTOR};
use ferux_core::cpu::idt::Registers;
use ferux_core::cpu::trigger::PATTERNS;
use ferux_core::cpu::user_mode::{self, Exception, Exit, UserContext};
use ferux_core::cpu::{self, gdt, idt};
use ferux_core::paging::user_space::{self, Access, UserSpace};
use ferux_core::paging::{self, PAGE_SIZE};
use ferux_core::qemu::{self, Outcome};
use ferux_core::{frames, stack, thread, timer};
use kernel::system_calls::{self, Kernel, Next};
use kernel::{error, info, log};

ferux_core::entry_point!(main);

/// Where each program has its pages. The stack grows down from the end of its page.
const CODE: u64 = 0x40_0000;
const DATA: u64 = 0x50_0000;
const STACK_PAGE: u64 = 0x7fff_ffff_e000;
const STACK: u64 = STACK_PAGE + PAGE_SIZE;

const DEBUG: u8 = 1;
const BREAKPOINT: u8 = 3;
const GENERAL_PROTECTION: u8 = 13;

/// `int3`, which ends a run without a fault.
const INT3: u8 = 0xcc;

/// A number that no system call has.
const UNKNOWN: u64 = 0x1000;

/// The number of threads that make system calls at the same time, and how many unknown
/// calls each one makes before it ends itself.
const THREADS: u64 = 3;
const CALLS: u64 = 500;

static FAILURES: AtomicU32 = AtomicU32::new(0);

fn main() -> ! {
    log::init();
    gdt::init().expect("the GDT is loaded only once, here");
    idt::init(log::report_breakpoint).expect("the IDT is loaded only once, here");
    stack::protect().expect("the stack guard pages are unmapped only once, here");
    frames::init().expect("the memory map has usable memory");
    paging::init().expect("the page tables are switched only once, here");
    timer::init(None).expect("the timer is started only once, here");
    cpu::enable_interrupts().expect("the IDT is loaded and no lock is held");
    thread::init().expect("threads are started only once, here");

    check_registers();
    check_flags();
    check_exit();
    check_vectors();
    check_threads();

    qemu::exit(if FAILURES.load(Ordering::Relaxed) == 0 {
        Outcome::Success
    } else {
        Outcome::Failure
    })
}

/// The kernel gets all registers, and the answer changes only four of them.
fn check_registers() {
    let (mut context, mut space) = program(&[
        0xcd, VECTOR, // int 0x80
        INT3,   // at 2
    ]);
    context.registers = PATTERNS;
    let (exit, kept) = user_mode::run_checking_registers(&mut context, &mut space);
    check(
        "a system call returns to the kernel",
        exit == Exit::SystemCall,
    );
    check("the kernel gets its own registers back", kept);
    let called = UserContext {
        registers: PATTERNS,
        ..UserContext::new(CODE + 2, STACK)
    };
    check(
        "the kernel sees every register of the program",
        context == called,
    );
    check(
        "a call may wait, and uses the page tables and the stack segment of the kernel",
        cpu::may_wait()
            && user_space::kernel_tables_in_use()
            && gdt::active().stack_segment == gdt::KERNEL_DATA,
    );

    // RAX has the value of its pattern, which is not the number of a call.
    let next = system_calls::handle(&mut context, &mut Kernel { space: &space });
    let answer = Registers {
        rax: Error::UnknownCall.code(),
        rdx: 0,
        rcx: 0,
        r11: 0,
        ..PATTERNS
    };
    let exit = user_mode::run(&mut context, &mut space);
    check(
        "after an unknown call, the program goes on and sees the error",
        next == Next::Continue
            && exit == exception(BREAKPOINT, None)
            && context
                == UserContext {
                    registers: answer,
                    ..UserContext::new(CODE + 3, STACK)
                },
    );
}

/// The flags of a program stay, and do not matter to the kernel.
fn check_flags() {
    // All flags except the trap flag and the interrupt flag. `popfq` ignores the I/O
    // privilege level.
    let (mut context, mut space) = program(&[
        0x68, 0xd7, 0x7c, 0x25, 0x00, // push 0x257cd7
        0x9d, // popfq
        0xcd, VECTOR, // int 0x80
        0x9c,   // pushfq
        0x5b,   // pop rbx
        INT3,
    ]);
    context.registers.rax = UNKNOWN;
    let flags = 0x24_4cd7;
    let called = user_mode::run(&mut context, &mut space) == Exit::SystemCall
        && context.rflags == flags
        && system_calls::handle(&mut context, &mut Kernel { space: &space }) == Next::Continue;
    let exit = user_mode::run(&mut context, &mut space);
    check(
        "the flags of a program stay the same over a call",
        called
            && exit == exception(BREAKPOINT, None)
            // The program sees the interrupt flag. It is not a part of the context.
            && context.registers.rbx == flags | 0x200,
    );

    let (mut context, mut space) = program(&[
        0x68, 0x02, 0x01, 0x00, 0x00, // push 0x102
        0x9d, // popfq
        0xcd, VECTOR, // int 0x80
        0x90,   // nop, at 8
        INT3,
    ]);
    context.registers.rax = UNKNOWN;
    let called = user_mode::run(&mut context, &mut space) == Exit::SystemCall
        && context.rip == CODE + 8
        && system_calls::handle(&mut context, &mut Kernel { space: &space }) == Next::Continue;
    let exit = user_mode::run(&mut context, &mut space);
    check(
        "with the trap flag, a call works, and the next instruction traps",
        called && exit == exception(DEBUG, None) && context.rip == CODE + 9,
    );
}

/// A program ends itself with an exit code.
fn check_exit() {
    let (mut context, mut space) = program(&[
        0xbf, 42, 0, 0, 0, // mov edi, 42
        0xb8, 1, 0, 0, 0, // mov eax, 1
        0xcd, VECTOR, // int 0x80
        INT3,
    ]);
    check(
        "a program ends with its exit code",
        run_to_end(&mut context, &mut space, |_| ()) == Ok(42),
    );
    for code in [0, u64::MAX] {
        let (mut context, mut space) = program(&[0xcd, VECTOR, INT3]);
        context.registers.rax = Call::Exit.number();
        context.registers.rdi = code;
        check(
            "the exit code has all 64 bits",
            run_to_end(&mut context, &mut space, |_| ()) == Ok(code),
        );
    }
}

/// `int` works with two vectors. With any other one, the program gets a fault.
fn check_vectors() {
    let (_, mut space) = program(&[]);
    let mut right = true;
    for vector in 0..=u8::MAX {
        space
            .fill(CODE, &[0xcd, vector])
            .expect("the program has a code page");
        let mut context = UserContext::new(CODE, STACK);
        let exit = user_mode::run(&mut context, &mut space);
        let expected = match vector {
            VECTOR => Exit::SystemCall,
            BREAKPOINT => exception(BREAKPOINT, None),
            // The error code has the vector, times 8, and bit 1 for the IDT.
            _ => exception(GENERAL_PROTECTION, Some(u64::from(vector) * 8 + 2)),
        };
        if exit != expected {
            error!("int {vector:#x}: expected {expected:x?}, but got {exit:x?}");
            right = false;
        }
    }
    check("only the vectors 3 and 0x80 are open to programs", right);
}

/// Several threads make calls, and the timer switches between them. Some calls wait.
fn check_threads() {
    let handles = [(); THREADS as usize].map(|()| {
        thread::spawn("caller", || {
            let number = thread::current().map_or(0, |thread| thread.number());
            call_often(number << 32)
        })
        .expect("there is enough memory")
    });
    let own = call_often(1 << 60);
    let right = handles.into_iter().all(|handle| handle.join());
    check("system calls of several threads do not mix", own && right);
}

/// Runs a program that makes an unknown call again and again. It adds 1 to RBX and to its
/// memory before each one. At last it ends itself with the value of RBX as its exit code.
fn call_often(start: u64) -> bool {
    let (mut context, mut space) = program(&[
        0x48, 0xff, 0xc3, // inc rbx
        0x48, 0xff, 0x06, // inc qword ptr [rsi]
        0xb8, 0x00, 0x10, 0, 0, // mov eax, 0x1000
        0xcd, VECTOR, // int 0x80, the next instruction is at 13
        0x4c, 0x39, 0xe3, // cmp rbx, r12
        0x75, 0xee, // jne to the start
        0x48, 0x89, 0xdf, // mov rdi, rbx
        0xb8, 1, 0, 0, 0, // mov eax, 1
        0xcd, VECTOR, // int 0x80
        INT3,
    ]);
    context.registers = Registers {
        rbx: start,
        rsi: DATA,
        r12: start + CALLS,
        ..PATTERNS
    };
    let first = context.registers;
    let mut calls = 0;
    let mut right = true;
    let end = run_to_end(&mut context, &mut space, |context| {
        if context.registers.rax != UNKNOWN {
            return;
        }
        calls += 1;
        // The answer of the call before is still in RDX, RCX and R11.
        let old = if calls == 1 {
            first
        } else {
            Registers {
                rdx: 0,
                rcx: 0,
                r11: 0,
                ..first
            }
        };
        let expected = Registers {
            rax: UNKNOWN,
            rbx: start + calls,
            ..old
        };
        if context.registers != expected || context.rip != CODE + 13 {
            error!("call {calls} of {start:#x}: {context:x?}");
            right = false;
        }
        if calls % 50 == 0 {
            thread::sleep(Duration::from_millis(1));
        }
    });
    if end != Ok(start + CALLS) {
        error!("the program {start:#x} ended with {end:x?}");
    }
    right && calls == CALLS && end == Ok(start + CALLS) && space.read_u64(DATA) == Ok(CALLS)
}

/// Runs a program until it ends itself, and returns its exit code. `on_call` sees the
/// registers at each system call. Returns any other reason for the end as an error.
fn run_to_end(
    context: &mut UserContext,
    space: &mut UserSpace,
    mut on_call: impl FnMut(&UserContext),
) -> Result<u64, Exit> {
    loop {
        match user_mode::run(context, space) {
            Exit::SystemCall => {
                on_call(context);
                if let Next::End(code) = system_calls::handle(context, &mut Kernel { space }) {
                    return Ok(code);
                }
            }
            other => return Err(other),
        }
    }
}

/// A new program with this code, and one page each for data and its stack.
fn program(code: &[u8]) -> (UserContext, UserSpace) {
    let mut space = UserSpace::new().expect("there is enough memory");
    for (address, access) in [
        (CODE, Access::Executable),
        (DATA, Access::Writable),
        (STACK_PAGE, Access::Writable),
    ] {
        space
            .map(address, 1, access)
            .expect("the page is free, and there is enough memory");
    }
    space.fill(CODE, code).expect("the program has a code page");
    (UserContext::new(CODE, STACK), space)
}

fn exception(vector: u8, error_code: Option<u64>) -> Exit {
    Exit::Exception(Exception {
        vector,
        error_code,
        address: None,
    })
}

fn check(name: &str, ok: bool) {
    if ok {
        info!("ok: {name}");
    } else {
        error!("failed: {name}");
        FAILURES.fetch_add(1, Ordering::Relaxed);
    }
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, |token, info| {
        log::report_panic(token, info);
        qemu::exit(Outcome::Failure)
    })
}
