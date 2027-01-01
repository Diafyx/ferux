//! Test kernel: programs write text, read the time and sleep with system calls.
//!
//! The programs are a few instructions of machine code. `cargo xtask test` looks for the
//! lines of the programs in the serial output, and for lines that must not be there.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

use core::panic::PanicInfo;
use core::sync::atomic::{AtomicBool, Ordering};

use ferux_abi::{Call, Error, MAX_TEXT, VECTOR};
use ferux_core::cpu::trigger::PATTERNS;
use ferux_core::cpu::user_mode::{self, Exit, UserContext};
use ferux_core::cpu::{self, gdt, idt};
use ferux_core::paging::user_space::{Access, UserSpace};
use ferux_core::paging::{self, PAGE_SIZE};
use ferux_core::{frames, stack, thread, timer};
use kernel::system_calls::{self, Kernel, Next};
use kernel::{error, info, log};

ferux_core::entry_point!(main);

/// Where each program has its code and its data, one page each. Nothing is mapped after
/// the data.
const CODE: u64 = 0x40_0000;
const DATA: u64 = 0x50_0000;
const DATA_END: u64 = DATA + PAGE_SIZE;

/// A text that no call may write.
const HIDDEN: &[u8] = b"This text must not appear";

/// Whether the program of the other thread has called `sleep_until`.
static SLEEPS: AtomicBool = AtomicBool::new(false);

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

    check_text();
    check_wrong_texts();
    check_time();
    check_two_programs();

    info!("All checks are done");
    cpu::halt_forever()
}

/// The lines of a text get to the log. The test runner looks for them.
fn check_text() {
    for text in [
        b"Hello from user mode\na second line\n".as_slice(),
        b"a\x1b[2Jb",
    ] {
        let length = text.len() as u64;
        let answer = call(text, Call::ConsoleWrite, [DATA, length]);
        check("a program writes text", answer == Ok(0));
    }
}

/// A wrong address or length is an error, and nothing is written.
fn check_wrong_texts() {
    let kernel = HIDDEN.as_ptr() as u64;
    let length = HIDDEN.len() as u64;
    for (name, address, length, error) in [
        ("address 0", 0, length, Error::BadAddress),
        ("memory of the kernel", kernel, length, Error::BadAddress),
        ("no memory", DATA_END, length, Error::BadAddress),
        ("a wrong end", DATA, MAX_TEXT + 1, Error::TextTooLong),
        ("a huge length", DATA, u64::MAX, Error::TextTooLong),
        (
            "an end after the address space",
            u64::MAX,
            length,
            Error::BadAddress,
        ),
    ] {
        check(
            name,
            call(HIDDEN, Call::ConsoleWrite, [address, length]) == Err(error),
        );
    }
    // The first part of this text is in the last bytes of the page, and the rest is not
    // mapped.
    let (mut context, mut space) = program(&[0xcd, VECTOR, 0xcc]);
    space
        .write(DATA_END - length, HIDDEN)
        .expect("the program has a data page");
    context.registers.rax = Call::ConsoleWrite.number();
    context.registers.rdi = DATA_END - length;
    context.registers.rsi = length + 1;
    check(
        "a text that ends after the memory of the program",
        answer(&mut context, &mut space) == Err(Error::BadAddress),
    );
}

/// The clock of a program moves, and a sleep lasts until the given time.
fn check_time() {
    let before = timer::uptime().as_nanos();
    let now = call(b"", Call::TimeNow, [0, 0]);
    let after = timer::uptime().as_nanos();
    check(
        "a program reads the time",
        now.is_ok_and(|now| (before..=after).contains(&u128::from(now))),
    );
    // Reads the time, sleeps until 50 ms later, reads the time again, and ends with the
    // difference to the time that it has waited for.
    let (mut context, mut space) = program(&[
        0xb8, 3, 0, 0, 0, // mov eax, 3
        0xcd, VECTOR, // int 0x80
        0x48, 0x8d, 0xba, 0x80, 0xf0, 0xfa, 0x02, // lea rdi, [rdx + 50000000]
        0x48, 0x89, 0xfb, // mov rbx, rdi
        0xb8, 4, 0, 0, 0, // mov eax, 4
        0xcd, VECTOR, // int 0x80
        0xb8, 3, 0, 0, 0, // mov eax, 3
        0xcd, VECTOR, // int 0x80
        0x48, 0x29, 0xda, // sub rdx, rbx
        0x48, 0x89, 0xd7, // mov rdi, rdx
        0xb8, 1, 0, 0, 0, // mov eax, 1
        0xcd, VECTOR, // int 0x80
    ]);
    let start = timer::uptime();
    let late = run_to_end(&mut context, &mut space, |_| ());
    let time = timer::uptime() - start;
    // A sleep that ends too early gives a negative number, so a very large one here.
    check(
        "a sleep lasts until the given time",
        late.is_ok_and(|late| late < 1 << 63) && time.as_millis() >= 50,
    );
    check(
        "a sleep until a time in the past ends at once",
        call(b"", Call::SleepUntil, [0, 0]) == Ok(0),
    );
}

/// One program runs while another one sleeps. The sleep never ends, so this does not
/// depend on any time.
fn check_two_programs() {
    let _never_ends = thread::spawn("sleeper", || {
        let (mut context, mut space) = program(&[0xcd, VECTOR]);
        context.registers.rax = Call::SleepUntil.number();
        context.registers.rdi = u64::MAX;
        let end = run_to_end(&mut context, &mut space, |_| {
            SLEEPS.store(true, Ordering::Release);
        });
        error!("failed: the sleep has ended with {end:?}");
    })
    .expect("there is enough memory");
    while !SLEEPS.load(Ordering::Acquire) {
        thread::yield_now();
    }
    let mut right = true;
    for _ in 0..50 {
        // The other program gets into its sleep during one of these, at the latest.
        thread::yield_now();
        right &= call(b"", Call::TimeNow, [0, 0]).is_ok();
    }
    check("one program runs while another one sleeps", right);
}

/// A new program makes one call with two arguments, and has `text` in its data. Returns
/// the answer that it gets.
fn call(text: &[u8], call: Call, arguments: [u64; 2]) -> Result<u64, Error> {
    let (mut context, mut space) = program(&[
        0xcd, VECTOR, // int 0x80
        0xcc,   // int3
    ]);
    space
        .write(DATA, text)
        .expect("the program has a data page");
    context.registers = PATTERNS;
    context.registers.rax = call.number();
    [context.registers.rdi, context.registers.rsi] = arguments;
    answer(&mut context, &mut space)
}

/// Runs the one call of a program, and returns the answer. Checks that the other registers
/// stay the same.
fn answer(context: &mut UserContext, space: &mut UserSpace) -> Result<u64, Error> {
    let called = user_mode::run(context, space) == Exit::SystemCall;
    let before = *context;
    let next = system_calls::handle(context, &mut Kernel { space });
    let breakpoint = matches!(user_mode::run(context, space), Exit::Exception(e) if e.vector == 3);
    let mut expected = before;
    expected.rip += 1;
    expected.registers.rax = context.registers.rax;
    expected.registers.rdx = context.registers.rdx;
    expected.registers.rcx = 0;
    expected.registers.r11 = 0;
    if !called || next != Next::Continue || !breakpoint || *context != expected {
        error!("failed: a call from {before:x?} gave {context:x?}");
    }
    match Error::from_code(context.registers.rax) {
        Some(error) => Err(error),
        None => Ok(context.registers.rdx),
    }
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

/// A new program with this code and one page for data. It has no stack.
fn program(code: &[u8]) -> (UserContext, UserSpace) {
    let mut space = UserSpace::new().expect("there is enough memory");
    for (address, access) in [(CODE, Access::Executable), (DATA, Access::Writable)] {
        space
            .map(address, 1, access)
            .expect("the page is free, and there is enough memory");
    }
    space.fill(CODE, code).expect("the program has a code page");
    (UserContext::new(CODE, 0), space)
}

fn check(name: &str, ok: bool) {
    if ok {
        info!("ok: {name}");
    } else {
        error!("failed: {name}");
    }
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    ferux_core::panic::report_and_halt(info, log::report_panic)
}
