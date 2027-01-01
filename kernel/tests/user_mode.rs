//! Test kernel: code runs in user mode, and the kernel goes on after each of its
//! exceptions.
//!
//! The programs are a few instructions of machine code. They show that all registers
//! go in and come out, that a program sees no value of the kernel, and that it can use
//! only its own memory and no privileged instruction. Several threads run programs at
//! the same time. Logs each check, then reports the result to QEMU.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::panic::PanicInfo;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use ferux_core::cpu::idt::{Frame, Registers};
use ferux_core::cpu::trigger::PATTERNS;
use ferux_core::cpu::user_mode::{self, ContextError, Exception, Exit, UserContext};
use ferux_core::cpu::{self, gdt, idt, protection};
use ferux_core::paging::user_space::{Access, UserSpace};
use ferux_core::paging::{self, PAGE_SIZE};
use ferux_core::qemu::{self, Outcome};
use ferux_core::{frames, stack, thread, timer};
use kernel::{error, info, log};

ferux_core::entry_point!(main);

/// Where each program has its pages. The code is executable, the data writable, and the
/// constants are read-only. The stack grows down from the end of its page.
const CODE: u64 = 0x40_0000;
const DATA: u64 = 0x50_0000;
const CONSTANTS: u64 = 0x60_0000;
const STACK_PAGE: u64 = 0x7fff_ffff_e000;
const STACK: u64 = STACK_PAGE + PAGE_SIZE;

/// An address that is not canonical: bits 63 to 47 are not all equal.
const NOT_CANONICAL: u64 = 0x5555_5555_5555_5555;

/// `int3`, which ends a run without a fault.
const INT3: u8 = 0xcc;

const DIVIDE_ERROR: u8 = 0;
const DEBUG: u8 = 1;
const BREAKPOINT: u8 = 3;
const INVALID_OPCODE: u8 = 6;
const DEVICE_NOT_AVAILABLE: u8 = 7;
const STACK_FAULT: u8 = 12;
const GENERAL_PROTECTION: u8 = 13;
const PAGE_FAULT: u8 = 14;

/// The number of threads that run programs at the same time, and how often each one
/// does.
const THREADS: u64 = 3;
const RUNS: u64 = 500;

/// Memory of the kernel, which no program may read or change.
static SECRET: AtomicU64 = AtomicU64::new(0x5ec2_e700_5ec2_e700);

/// How often the breakpoint function of the kernel ran.
static BREAKPOINTS: AtomicU32 = AtomicU32::new(0);

static FAILURES: AtomicU32 = AtomicU32::new(0);

fn on_breakpoint(_: &Frame) {
    BREAKPOINTS.fetch_add(1, Ordering::Relaxed);
}

fn main() -> ! {
    log::init();
    gdt::init().expect("the GDT is loaded only once, here");
    idt::init(on_breakpoint).expect("the IDT is loaded only once, here");
    stack::protect().expect("the stack guard pages are unmapped only once, here");
    frames::init().expect("the memory map has usable memory");
    paging::init().expect("the page tables are switched only once, here");
    timer::init(None).expect("the timer is started only once, here");
    cpu::enable_interrupts().expect("the IDT is loaded and no lock is held");

    check_registers();
    check_segments();
    check_flags();
    check_memory();
    check_exceptions();
    check_table_addresses();
    check_refused();
    check(
        "the kernel's breakpoint function did not run for programs",
        BREAKPOINTS.load(Ordering::Relaxed) == 0,
    );
    // Once before, because the first program can need page tables for the kernel heap.
    let free = frames::counts().free;
    check_exceptions();
    check("no frame is lost", frames::counts().free == free);

    thread::init().expect("threads are started only once, here");
    check_threads();

    qemu::exit(if FAILURES.load(Ordering::Relaxed) == 0 {
        Outcome::Success
    } else {
        Outcome::Failure
    })
}

/// All registers go into a program and come out again, and the ones of the kernel stay.
fn check_registers() {
    let (mut context, mut space) = program(&[INT3]);
    // Without this, a value of 0 could be left over from the program before.
    let mut noise = UserContext {
        registers: PATTERNS,
        ..context
    };
    user_mode::run(&mut noise, &mut space);
    let exit = user_mode::run(&mut context, &mut space);
    check(
        "a breakpoint of a program returns to the kernel",
        exit == exception(BREAKPOINT, None, None),
    );
    check(
        "a new program sees 0 in every register",
        context
            == UserContext {
                rip: CODE + 1,
                ..UserContext::new(CODE, STACK)
            },
    );
    check(
        "interrupts are on again after a run",
        cpu::interrupts_enabled(),
    );
    check(
        "the kernel has its own stack segment again",
        gdt::active().stack_segment == gdt::KERNEL_DATA,
    );

    // Adds another number to each register, takes 16 from RSP, and then changes RAX.
    let (mut context, mut space) = program(&[
        0x48, 0x83, 0xc0, 1, // add rax, 1
        0x48, 0x83, 0xc3, 2, // add rbx, 2
        0x48, 0x83, 0xc1, 3, // add rcx, 3
        0x48, 0x83, 0xc2, 4, // add rdx, 4
        0x48, 0x83, 0xc6, 5, // add rsi, 5
        0x48, 0x83, 0xc7, 6, // add rdi, 6
        0x48, 0x83, 0xc5, 7, // add rbp, 7
        0x49, 0x83, 0xc0, 8, // add r8, 8
        0x49, 0x83, 0xc1, 9, // add r9, 9
        0x49, 0x83, 0xc2, 10, // add r10, 10
        0x49, 0x83, 0xc3, 11, // add r11, 11
        0x49, 0x83, 0xc4, 12, // add r12, 12
        0x49, 0x83, 0xc5, 13, // add r13, 13
        0x49, 0x83, 0xc6, 14, // add r14, 14
        0x49, 0x83, 0xc7, 15, // add r15, 15
        0x48, 0x8d, 0x64, 0x24, 0xf0, // lea rsp, [rsp - 16]
        INT3, // at 0x41
        0xb8, 42, 0, 0, 0,    // mov eax, 42
        INT3, // at 0x47
    ]);
    context.registers = PATTERNS;
    let (exit, kept) = user_mode::run_checking_registers(&mut context, &mut space);
    let expected = Registers {
        rax: PATTERNS.rax.wrapping_add(1),
        rbx: PATTERNS.rbx.wrapping_add(2),
        rcx: PATTERNS.rcx.wrapping_add(3),
        rdx: PATTERNS.rdx.wrapping_add(4),
        rsi: PATTERNS.rsi.wrapping_add(5),
        rdi: PATTERNS.rdi.wrapping_add(6),
        rbp: PATTERNS.rbp.wrapping_add(7),
        r8: PATTERNS.r8.wrapping_add(8),
        r9: PATTERNS.r9.wrapping_add(9),
        r10: PATTERNS.r10.wrapping_add(10),
        r11: PATTERNS.r11.wrapping_add(11),
        r12: PATTERNS.r12.wrapping_add(12),
        r13: PATTERNS.r13.wrapping_add(13),
        r14: PATTERNS.r14.wrapping_add(14),
        r15: PATTERNS.r15.wrapping_add(15),
    };
    check(
        "every register goes in and comes out",
        exit == exception(BREAKPOINT, None, None)
            && context.registers == expected
            && context.rip == CODE + 0x42
            && context.rsp == STACK - 16,
    );
    check(
        "interrupts are off on the way there, and the kernel gets its own registers back",
        kept,
    );
    user_mode::run(&mut context, &mut space);
    check(
        "the program goes on after the breakpoint",
        context.registers
            == Registers {
                rax: 42,
                ..expected
            }
            && context.rip == CODE + 0x48,
    );
}

/// A program sees its own segments, also if the one before has changed them.
fn check_segments() {
    let (mut context, mut space) = program(&[
        0x31, 0xc0, // xor eax, eax
        0x8e, 0xd8, // mov ds, eax
        0x8e, 0xc0, // mov es, eax
        0x8e, 0xe0, // mov fs, eax
        0x8e, 0xe8, // mov gs, eax
        INT3,
    ]);
    let exit = user_mode::run(&mut context, &mut space);
    let (mut context, mut space) = program(&[
        0x8c, 0xd8, // mov eax, ds
        0x8c, 0xc3, // mov ebx, es
        0x8c, 0xe1, // mov ecx, fs
        0x8c, 0xea, // mov edx, gs
        0x8c, 0xd6, // mov esi, ss
        0x8c, 0xcf, // mov edi, cs
        INT3,
    ]);
    user_mode::run(&mut context, &mut space);
    let Registers {
        rax,
        rbx,
        rcx,
        rdx,
        rsi,
        rdi,
        ..
    } = context.registers;
    let data = u64::from(gdt::USER_DATA);
    check(
        "a program sees only the segments for programs",
        exit == exception(BREAKPOINT, None, None)
            && [rax, rbx, rcx, rdx, rsi] == [data; 5]
            && rdi == u64::from(gdt::USER_CODE),
    );
}

/// A program can change some flags, but not the ones that give it rights.
fn check_flags() {
    // All flags except the trap flag and the interrupt flag, also I/O privilege level 3.
    let (mut context, mut space) = program(&[
        0x68, 0xd7, 0x7c, 0x25, 0x00, // push 0x257cd7
        0x9d, // popfq
        0x9c, // pushfq
        0x58, // pop rax
        INT3, INT3,
    ]);
    let exit = user_mode::run(&mut context, &mut space);
    // Without the I/O privilege level and the resume flag, which `popfq` always clears.
    let flags = 0x24_4cd7;
    check(
        "a program cannot turn interrupts off or open the I/O ports",
        exit == exception(BREAKPOINT, None, None)
            // The program sees the interrupt flag. It is not a part of the context.
            && context.registers.rax == flags | 0x200
            && context.rflags == flags,
    );
    let exit = user_mode::run(&mut context, &mut space);
    check(
        "it goes on with the flags that it has set",
        exit == exception(BREAKPOINT, None, None) && context.rflags == flags,
    );
    let (mut context, mut space) = program(&[
        0x68, 0x02, 0x01, 0x00, 0x00, // push 0x102
        0x9d, // popfq
        0x90, // nop
        INT3,
    ]);
    check(
        "with the trap flag, a program ends with a debug exception",
        user_mode::run(&mut context, &mut space) == exception(DEBUG, None, None)
            && context.rip == CODE + 7,
    );
}

/// A program uses its own memory, and the kernel does not need its stack.
fn check_memory() {
    let count = [
        0x48, 0xff, 0x03, // inc qword ptr [rbx]
        0x48, 0x8b, 0x03, // mov rax, [rbx]
        INT3, 0xeb, 0xf7, // jmp to the start
    ];
    let (mut first, mut first_space) = program(&count);
    let (mut second, mut second_space) = program(&count);
    first.registers.rbx = DATA;
    second.registers.rbx = DATA;
    let mut right = true;
    for round in 1..=100 {
        user_mode::run(&mut first, &mut first_space);
        right &= first.registers.rax == round;
        if round % 2 == 0 {
            user_mode::run(&mut second, &mut second_space);
            right &= second.registers.rax == round / 2;
        }
    }
    check(
        "each program has its own memory",
        right && first_space.read_u64(DATA) == Ok(100) && second_space.read_u64(DATA) == Ok(50),
    );

    let secret = &raw const SECRET as u64;
    let mut right = true;
    for rsp in [0, 1, NOT_CANONICAL, secret + 8, u64::MAX] {
        let (mut context, mut space) = program(&[INT3]);
        context.rsp = rsp;
        let exit = user_mode::run(&mut context, &mut space);
        right &= exit == exception(BREAKPOINT, None, None) && context.rsp == rsp;
    }
    check(
        "the stack pointer of a program does not matter to the kernel",
        right && secret_is_safe(),
    );
}

/// Each forbidden instruction ends the run with the right exception.
fn check_exceptions() {
    let secret = &raw const SECRET as u64;
    let kernel_code = main as *const () as u64;
    let protection = |error_code| (GENERAL_PROTECTION, Some(error_code), None);
    let page_fault = |error_code, address| (PAGE_FAULT, Some(error_code), Some(address));
    let plain = |vector| (vector, None, None);
    let load: &[u8] = &[0x48, 0x8b, 0x03]; // mov rax, [rbx]
    let store: &[u8] = &[0x88, 0x03]; // mov [rbx], al
    let jump: &[u8] = &[0xff, 0xe3]; // jmp rbx

    // The name, the code, the value of RBX, and the exception.
    type Expected = (u8, Option<u64>, Option<u64>);
    let cases: &[(&str, &[u8], u64, Expected)] = &[
        ("hlt", &[0xf4], 0, protection(0)),
        ("cli", &[0xfa], 0, protection(0)),
        ("mov rax, cr3", &[0x0f, 0x20, 0xd8], 0, protection(0)),
        ("a read from an I/O port", &[0xe4, 0x64], 0, protection(0)),
        ("a write to an I/O port", &[0xe6, 0x80], 0, protection(0)),
        // Loads the data segment of the kernel, with `mov ds, ebx`.
        (
            "a segment of the kernel",
            &[0x8e, 0xdb],
            0x10,
            protection(0x10),
        ),
        // Entry 0 of the LDT, with ring 3. Bit 2 stands for the LDT, also in the error
        // code.
        ("a segment in the LDT", &[0x8e, 0xdb], 7, protection(4)),
        // The error code has the vector, times 8, and bit 1 for the IDT.
        ("int 14", &[0xcd, 14], 0, protection(14 * 8 + 2)),
        ("int 0x81", &[0xcd, 0x81], 0, protection(0x81 * 8 + 2)),
        ("syscall", &[0x0f, 0x05], 0, plain(INVALID_OPCODE)),
        ("ud2", &[0x0f, 0x0b], 0, plain(INVALID_OPCODE)),
        ("a division by zero", &[0xf7, 0xf1], 0, plain(DIVIDE_ERROR)),
        // In the error code of a page fault, 1 stands for a page that is mapped, 2 for a
        // write, 4 for user mode, and 0x10 for an instruction.
        ("a read of address 0", load, 0, page_fault(0x4, 0)),
        (
            "a read of kernel memory",
            load,
            secret,
            page_fault(0x5, secret),
        ),
        (
            "a write to kernel memory",
            store,
            secret,
            page_fault(0x7, secret),
        ),
        (
            "a write to a constant",
            store,
            CONSTANTS,
            page_fault(0x7, CONSTANTS),
        ),
        ("a write to code", store, CODE, page_fault(0x7, CODE)),
        ("a jump to data", jump, DATA, page_fault(0x15, DATA)),
        (
            "a jump to a constant",
            jump,
            CONSTANTS,
            page_fault(0x15, CONSTANTS),
        ),
        (
            "a jump to kernel code",
            jump,
            kernel_code,
            page_fault(0x15, kernel_code),
        ),
        ("a jump to address 0", jump, 0, page_fault(0x14, 0)),
        (
            "fninit (x87)",
            &[0xdb, 0xe3],
            0,
            plain(DEVICE_NOT_AVAILABLE),
        ),
        ("fld1 (x87)", &[0xd9, 0xe8], 0, plain(DEVICE_NOT_AVAILABLE)),
        (
            "fxsave",
            &[0x0f, 0xae, 0x03],
            DATA,
            plain(DEVICE_NOT_AVAILABLE),
        ),
        (
            "movd mm0, eax (MMX)",
            &[0x0f, 0x6e, 0xc0],
            0,
            plain(INVALID_OPCODE),
        ),
        (
            "xorps xmm0, xmm0 (SSE)",
            &[0x0f, 0x57, 0xc0],
            0,
            plain(INVALID_OPCODE),
        ),
        (
            "ldmxcsr (SSE)",
            &[0x0f, 0xae, 0x13],
            DATA,
            plain(INVALID_OPCODE),
        ),
        (
            "vzeroupper (AVX)",
            &[0xc5, 0xf8, 0x77],
            0,
            plain(INVALID_OPCODE),
        ),
    ];
    for &(name, code, rbx, (vector, error_code, address)) in cases {
        let (mut context, mut space) = program(code);
        context.registers.rbx = rbx;
        check_exit(
            name,
            user_mode::run(&mut context, &mut space),
            exception(vector, error_code, address),
        );
    }

    // Here, the exception depends on the CPU.
    let (mut context, mut space) = program(&[0x0f, 0x34]);
    let exit = user_mode::run(&mut context, &mut space);
    check(
        "sysenter",
        // CPUs of AMD do not have it in 64-bit mode.
        [
            exception(GENERAL_PROTECTION, Some(0), None),
            exception(INVALID_OPCODE, None, None),
        ]
        .contains(&exit),
    );
    // The manuals say that an address that is not canonical causes no page fault. QEMU
    // 8.2.2 reports one for user mode.
    let (mut context, mut space) = program(jump);
    context.registers.rbx = NOT_CANONICAL;
    check_exit_in(
        "a jump to an address that is not canonical",
        user_mode::run(&mut context, &mut space),
        &[
            exception(GENERAL_PROTECTION, Some(0), None),
            exception(PAGE_FAULT, Some(0x14), Some(NOT_CANONICAL)),
        ],
    );
    // `push rax`. The manuals name a stack fault. QEMU 11.1.0 does not make a difference
    // between the stack and other memory, and reports a general protection fault.
    let (mut context, mut space) = program(&[0x50]);
    context.rsp = NOT_CANONICAL;
    check_exit_in(
        "a push to an address that is not canonical",
        user_mode::run(&mut context, &mut space),
        &[
            exception(STACK_FAULT, Some(0), None),
            exception(GENERAL_PROTECTION, Some(0), None),
            exception(PAGE_FAULT, Some(0x6), Some(NOT_CANONICAL - 8)),
        ],
    );
    check("the memory of the kernel did not change", secret_is_safe());
}

/// A program cannot read the addresses of the CPU's tables, if the CPU can forbid that.
fn check_table_addresses() {
    let umip = protection::active().umip;
    info!("CPU protections: {}", protection::active());
    let cases: &[(&str, &[u8])] = &[
        ("sgdt", &[0x0f, 0x01, 0x03, INT3]), // sgdt [rbx]
        ("sidt", &[0x0f, 0x01, 0x0b, INT3]), // sidt [rbx]
        ("sldt", &[0x0f, 0x00, 0xc0, INT3]), // sldt eax
        ("str", &[0x0f, 0x00, 0xc8, INT3]),  // str eax
        ("smsw", &[0x0f, 0x01, 0xe0, INT3]), // smsw eax
    ];
    for &(name, code) in cases {
        let (mut context, mut space) = program(code);
        context.registers.rbx = DATA;
        let expected = if umip {
            exception(GENERAL_PROTECTION, Some(0), None)
        } else {
            exception(BREAKPOINT, None, None)
        };
        check_exit(name, user_mode::run(&mut context, &mut space), expected);
    }
}

/// `run` refuses a context that would fault in the kernel or give rights to a program.
fn check_refused() {
    let (context, mut space) = program(&[INT3]);
    let mut refused = |context: UserContext, error| {
        let mut after = context;
        user_mode::run(&mut after, &mut space) == Exit::InvalidContext(error)
            && after == context
            && cpu::interrupts_enabled()
    };
    let kernel_code = main as *const () as u64;
    check(
        "an instruction pointer outside the range for programs is refused",
        [0, STACK, 0x8000_0000_0000, NOT_CANONICAL, kernel_code]
            .into_iter()
            .all(|rip| {
                refused(
                    UserContext { rip, ..context },
                    ContextError::InstructionPointer,
                )
            }),
    );
    // The interrupt flag, the I/O privilege level, and virtual 8086 mode.
    check(
        "flags that give rights are refused",
        [1 << 9, 1 << 12, 1 << 13, 1 << 17].into_iter().all(|flag| {
            refused(
                UserContext {
                    rflags: 2 | flag,
                    ..context
                },
                ContextError::Flags,
            )
        }),
    );
}

/// Several threads run programs, each on a stack of its own, and the timer switches
/// between them.
fn check_threads() {
    let handles = [(); THREADS as usize].map(|()| {
        thread::spawn("runner", || {
            let number = thread::current().map_or(0, |thread| thread.number());
            run_often(number << 32)
        })
        .expect("there is enough memory")
    });
    let own = run_often(1 << 60);
    let right = handles.into_iter().all(|handle| handle.join());
    check("programs of several threads do not mix", own && right);
}

/// Runs one program again and again, which adds 1 to RAX and to its memory each time.
fn run_often(start: u64) -> bool {
    let (mut context, mut space) = program(&[
        0x48, 0xff, 0xc0, // inc rax
        0x48, 0xff, 0x03, // inc qword ptr [rbx]
        INT3, 0xeb, 0xf7, // jmp to the start
    ]);
    context.registers = PATTERNS;
    context.registers.rax = start;
    context.registers.rbx = DATA;
    for run in 1..=RUNS {
        let exit = user_mode::run(&mut context, &mut space);
        let expected = Registers {
            rax: start + run,
            rbx: DATA,
            ..PATTERNS
        };
        if exit != exception(BREAKPOINT, None, None) || context.registers != expected {
            error!("run {run} of {start:#x}: {exit:?}, {context:x?}");
            return false;
        }
        if run % 50 == 0 {
            thread::yield_now();
        }
    }
    space.read_u64(DATA) == Ok(RUNS)
}

/// A new program with this code, and one page each for data, constants and its stack.
fn program(code: &[u8]) -> (UserContext, UserSpace) {
    let mut space = UserSpace::new().expect("there is enough memory");
    for (address, access) in [
        (CODE, Access::Executable),
        (DATA, Access::Writable),
        (CONSTANTS, Access::ReadOnly),
        (STACK_PAGE, Access::Writable),
    ] {
        space
            .map(address, 1, access)
            .expect("the page is free, and there is enough memory");
    }
    space.fill(CODE, code).expect("the program has a code page");
    (UserContext::new(CODE, STACK), space)
}

fn exception(vector: u8, error_code: Option<u64>, address: Option<u64>) -> Exit {
    Exit::Exception(Exception {
        vector,
        error_code,
        address,
    })
}

fn secret_is_safe() -> bool {
    SECRET.load(Ordering::Relaxed) == 0x5ec2_e700_5ec2_e700
}

fn check_exit(name: &str, exit: Exit, expected: Exit) {
    check_exit_in(name, exit, &[expected]);
}

/// As [`check_exit`], if CPUs or versions of QEMU differ.
fn check_exit_in(name: &str, exit: Exit, expected: &[Exit]) {
    let ok = expected.contains(&exit);
    if !ok {
        error!("expected {expected:x?}, but got {exit:x?}");
    }
    check(name, ok);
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
