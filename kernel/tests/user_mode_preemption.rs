//! Test kernel: programs that do not give up the CPU core share it with each other and
//! with the kernel.
//!
//! Two programs hold a value of their own in every register and compare all of them in a
//! long loop, again and again. A third one does this with the segment registers, and
//! never ends. A wrong value fails the test. Meanwhile, the main thread gets its turns,
//! the timer counts, and a key press wakes a thread. `cargo xtask test` sends the key.
//! Logs each check, then reports the result to QEMU.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::panic::PanicInfo;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use ferux_core::cpu::idt::Registers;
use ferux_core::cpu::trigger::PATTERNS;
use ferux_core::cpu::user_mode::{self, Exception, Exit, UserContext};
use ferux_core::cpu::{self, gdt, idt};
use ferux_core::keyboard::{self, Input};
use ferux_core::paging::PAGE_SIZE;
use ferux_core::paging::user_space::{self, Access, UserSpace};
use ferux_core::qemu::{self, Outcome};
use ferux_core::thread::{self, switch_test};
use ferux_core::{frames, paging, timer};
use kernel::{error, info, log};

ferux_core::entry_point!(main);

/// Where each program has its pages. The addresses are the same in all of them.
const CODE: u64 = 0x40_0000;
const DATA: u64 = 0x50_0000;
const CONSTANTS: u64 = 0x60_0000;
const STACK_PAGE: u64 = 0x7fff_ffff_e000;

const BREAKPOINT: u8 = 3;

/// How many turns the main thread waits for at least, and at most.
const TURNS: u64 = 30;
const MOST_TURNS: u64 = 500;

/// How often a program goes through its loop before it reports with a breakpoint.
const ROUNDS: u64 = 100_000;

/// How many reports each program must give after it was paused.
const REPORTS: u64 = 3;

/// How many turns the main thread has had.
static TURN: AtomicU64 = AtomicU64::new(0);

/// How many right reports the first and the second program have given. Only those count
/// where the main thread has run meanwhile, so the thread of the program was paused.
static REPORTED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Whether the program that never ends has started.
static ENDLESS: AtomicBool = AtomicBool::new(false);

fn main() -> ! {
    log::init();
    gdt::init().expect("the GDT is loaded only once, here");
    idt::init(log::report_breakpoint).expect("the IDT is loaded only once, here");
    frames::init().expect("the memory map has usable memory");
    paging::init().expect("the page tables are switched only once, here");
    timer::init(None).expect("the timer is started only once, here");
    cpu::enable_interrupts().expect("the IDT is loaded and no lock is held");
    keyboard::init().expect("the keyboard is started only once, here");
    thread::init().expect("threads are started only once, here");

    start("first", || count_reports(0));
    start("second", || count_reports(1));
    start("endless", run_forever);

    // The programs never give up their turn. So this thread runs again only if the timer
    // has paused the endless one.
    let before = timer::ticks();
    let reported = || {
        REPORTED
            .iter()
            .all(|reports| reports.load(Ordering::Relaxed) >= REPORTS)
    };
    let mut turns = 0;
    while turns < TURNS || (!reported() && turns < MOST_TURNS) {
        thread::yield_now();
        check_state();
        turns = TURN.fetch_add(1, Ordering::Relaxed) + 1;
    }
    info!("turns of the main thread: {turns}, reports: {REPORTED:?}");
    check(
        "each program goes on with its own registers and data after a pause",
        reported(),
    );
    check(
        "a program that never ends has started",
        ENDLESS.load(Ordering::Relaxed),
    );
    check(
        "the timer counts while they run",
        timer::ticks() >= before + turns,
    );

    // This one is paused by the timer too.
    let kernel_code = thread::spawn("kernel code", || {
        switch_test::hold_registers(0x0303_0000_0000_0000)
    })
    .expect("there is enough memory");
    switch_test::watch_registers(1, TURNS);
    check(
        "kernel code between the programs keeps its registers",
        kernel_code.join(),
    );
    check_state();

    info!("READY");
    let key = keyboard::read();
    check(
        "a key wakes a thread while they run",
        matches!(key, Input::Byte(_)),
    );
    check_state();
    qemu::exit(Outcome::Success)
}

fn start(name: &str, program: fn() -> !) {
    thread::spawn(name, move || program()).expect("there is enough memory");
}

/// Checks that this thread has nothing of a program.
fn check_state() {
    let right = user_space::kernel_tables_in_use()
        && gdt::active().stack_segment == gdt::KERNEL_DATA
        && cpu::may_wait();
    if !right {
        check("a thread of the kernel has the state of the kernel", false);
    }
}

/// Runs the first or the second program again and again, and counts its reports.
fn count_reports(index: usize) -> ! {
    let (start, mut space) = with_registers(0x0101_0000_0000_0000 * (index as u64 + 1));
    let mut context = start;
    loop {
        fill(&mut space, DATA + 8, ROUNDS);
        let turn = TURN.load(Ordering::Relaxed);
        let exit = user_mode::run(&mut context, &mut space);
        let report = Exit::Exception(Exception {
            vector: BREAKPOINT,
            error_code: None,
            address: None,
        });
        if exit != report
            || context.registers != start.registers
            || context.rsp != start.rsp
            || space.read_u64(DATA + 8) != Ok(0)
        {
            fail(exit, &context);
        }
        if TURN.load(Ordering::Relaxed) != turn {
            REPORTED[index].fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Runs the program that never ends.
fn run_forever() -> ! {
    let (mut context, mut space) = with_segments();
    ENDLESS.store(true, Ordering::Relaxed);
    let exit = user_mode::run(&mut context, &mut space);
    fail(exit, &context)
}

/// Ends the test, because a program has found a wrong value or has reported one.
fn fail(exit: Exit, context: &UserContext) -> ! {
    cpu::without_interrupts(|| {
        error!("failed: a program ended with {exit:?}, {context:x?}");
        qemu::exit(Outcome::Failure)
    })
}

/// A program that holds `first` and the numbers after it in all registers. In a loop, it
/// compares each register with a constant of its own and uses its stack. It counts its
/// data at `DATA + 8` down, reports with a breakpoint at 0, and starts again.
fn with_registers(first: u64) -> (UserContext, UserSpace) {
    // The stack pointer is not aligned to 16, and different too.
    let rsp = STACK_PAGE + PAGE_SIZE - (first >> 56) * 8;
    let value = |number: u64| if number == 4 { rsp } else { first + number };

    let mut code = Code::new();
    // The registers in the order in which the CPU counts them. Number 4 is RSP.
    for number in 0..16 {
        let prefix = if number < 8 { 0x48 } else { 0x4c };
        // cmp register, [CONSTANTS + 8 * number]
        code.add(&[prefix, 0x3b, (number as u8 & 7) << 3 | 5]);
        code.add_distance(CONSTANTS + 8 * number);
        code.fail_if_not_equal();
    }
    // cmp rax, [DATA]. The page is writable, unlike the one with the constants.
    code.add(&[0x48, 0x3b, 0x05]);
    code.add_distance(DATA);
    code.fail_if_not_equal();
    // push rbx; pop rbx
    code.add(&[0x53, 0x5b]);
    // dec qword ptr [DATA + 8]
    code.add(&[0x48, 0xff, 0x0d]);
    code.add_distance(DATA + 8);
    // jnz to the start
    code.add(&[0x0f, 0x85]);
    code.add_distance(CODE);
    // int3; jmp to the start
    code.add(&[0xcc, 0xe9]);
    code.add_distance(CODE);

    let mut space = program(&code);
    for number in 0..16 {
        fill(&mut space, CONSTANTS + 8 * number, value(number));
    }
    fill(&mut space, DATA, value(0));
    let mut context = UserContext::new(CODE, rsp);
    context.registers = Registers {
        rax: value(0),
        rcx: value(1),
        rdx: value(2),
        rbx: value(3),
        rbp: value(5),
        rsi: value(6),
        rdi: value(7),
        r8: value(8),
        r9: value(9),
        r10: value(10),
        r11: value(11),
        r12: value(12),
        r13: value(13),
        r14: value(14),
        r15: value(15),
    };
    (context, space)
}

/// A program that loads other values into the segment registers and compares them in a
/// loop. It also looks at the interrupt flag.
fn with_segments() -> (UserContext, UserSpace) {
    let mut code = Code::new();
    code.add(&[
        0x8e, 0xd8, // mov ds, eax
        0x8e, 0xc3, // mov es, ebx
        0x8e, 0xe1, // mov fs, ecx
        0x8e, 0xea, // mov gs, edx
    ]);
    let start = code.length;
    // mov esi, ds; cmp esi, eax. Then the same for ES and EBX, FS and ECX, GS and EDX.
    for compare in [
        [0x8c, 0xde, 0x39, 0xc6],
        [0x8c, 0xc6, 0x39, 0xde],
        [0x8c, 0xe6, 0x39, 0xce],
        [0x8c, 0xee, 0x39, 0xd6],
    ] {
        code.add(&compare);
        code.fail_if_not_equal();
    }
    code.add(&[
        0x9c, // pushfq
        0x5e, // pop rsi
        0x81, 0xe6, 0x00, 0x02, 0x00, 0x00, // and esi, 0x200
        0x81, 0xfe, 0x00, 0x02, 0x00, 0x00, // cmp esi, 0x200
    ]);
    code.fail_if_not_equal();
    // jmp to the first comparison
    code.add(&[0xe9]);
    code.add_distance(CODE + start as u64);

    let mut context = UserContext::new(CODE, STACK_PAGE + PAGE_SIZE);
    context.registers = PATTERNS;
    context.registers.rax = 0;
    context.registers.rbx = u64::from(gdt::USER_CODE);
    context.registers.rcx = u64::from(gdt::USER_DATA);
    // The same segment, but the lowest two bits of the selector are different.
    context.registers.rdx = u64::from(gdt::USER_DATA) & !0b11 | 0b01;
    (context, program(&code))
}

/// An address space with this code, and one page each for data, constants and the stack.
fn program(code: &Code) -> UserSpace {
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
    space
        .fill(CODE, &code.bytes)
        .expect("the program has a code page");
    space
}

fn fill(space: &mut UserSpace, address: u64, value: u64) {
    space
        .fill(address, &value.to_le_bytes())
        .expect("the program has a page there");
}

/// Machine code for the page at [`CODE`]. The rest of the bytes are `int3`.
struct Code {
    bytes: [u8; 512],
    length: usize,
}

impl Code {
    fn new() -> Self {
        Self {
            bytes: [0xcc; 512],
            length: 0,
        }
    }

    fn add(&mut self, bytes: &[u8]) {
        self.bytes[self.length..][..bytes.len()].copy_from_slice(bytes);
        self.length += bytes.len();
    }

    /// Adds the last 4 bytes of an instruction: the distance from its end to `target`.
    fn add_distance(&mut self, target: u64) {
        let end = CODE as i64 + self.length as i64 + 4;
        let distance = i32::try_from(target as i64 - end).expect("the target is near");
        self.add(&distance.to_le_bytes());
    }

    /// Ends the program with an invalid opcode if the last comparison was not equal.
    fn fail_if_not_equal(&mut self) {
        // Jumps over `ud2`.
        self.add(&[0x74, 2, 0x0f, 0x0b]);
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
